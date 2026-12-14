//! Offline metric replay into an explicitly supplied isolated database.
use crypto_market_monitor::{
    config::{Config, MetricRule},
    engine::{Engine, Observation},
    models::{Instrument, Level, MarketKind, OrderBook, decimal},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    path::PathBuf,
};
#[derive(Deserialize)]
struct Replay {
    config: PathBuf,
    database: PathBuf,
    samples: Vec<Sample>,
}
#[derive(Deserialize)]
struct Sample {
    kind: String,
    symbol: String,
    value: String,
    stamp: i64,
    context: String,
    #[serde(default)]
    stale: bool,
    #[serde(default)]
    restart: bool,
    #[serde(default)]
    versions: Vec<(String, i64, String)>,
    #[serde(default)]
    data_notifications: bool,
    #[serde(default)]
    good: Option<bool>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    error_type: Option<String>,
}
fn session_sample(engine: &mut Engine, s: &Sample) -> Result<(), Box<dyn std::error::Error>> {
    use crypto_market_monitor::{decimal_math::mul, feeds::Snapshot, public_api::Funding, session};
    let mut snapshot = Snapshot::default();
    let mut add_book = |venue: &str,
                        symbol: &str,
                        native: &str,
                        price: &str,
                        perp: bool|
     -> Result<(), Box<dyn std::error::Error>> {
        let pair = symbol.split(':').next().unwrap();
        let (base, quote) = pair.split_once('/').unwrap();
        let i = Instrument::new(
            venue.into(),
            symbol.into(),
            native.into(),
            if perp {
                MarketKind::Perpetual
            } else {
                MarketKind::Spot
            },
            base.into(),
            quote.into(),
            perp.then(|| "USDT".into()),
            perp.then(|| decimal("1").unwrap()),
        )?;
        let l = Level::new(decimal(price)?, decimal("10000")?)?;
        snapshot.books.insert(
            format!("{venue}:{symbol}"),
            OrderBook::new(
                i,
                vec![l.clone()],
                vec![l],
                Some(s.stamp),
                s.stamp,
                "offline".into(),
            )?,
        );
        Ok(())
    };
    for base in ["BTC", "ETH"] {
        add_book(
            "okx",
            &format!("{base}/USDT"),
            &format!("{base}-USDT"),
            "100.00",
            false,
        )?;
        add_book(
            "okx",
            &format!("{base}/USDT:USDT"),
            &format!("{base}-USDT-SWAP"),
            &mul(&decimal(&s.value)?, &100.into()).to_string(),
            true,
        )?;
    }
    add_book("bitstamp", "USDT/USD", "usdtusd", "1.0000", false)?;
    add_book("bitstamp", "USDC/USD", "usdcusd", &s.value, false)?;
    if s.context == "direct" {
        add_book("kraken", "USDE/USD", "USDEUSD", &s.value, false)?;
    }
    add_book("bybit", "USDE/USDT", "USDEUSDT", &s.value, false)?;
    for base in ["BTC", "ETH"] {
        snapshot.funding.insert(
            format!("{base}/USDT:USDT"),
            Funding {
                rate: decimal("0.0015")?,
                interval_ms: 28800000,
                settlement_ms: s.stamp + 28800000,
                source_ms: s.stamp,
                received_ms: s.stamp,
            },
        );
    }
    session::process(engine, &snapshot, s.stamp, s.data_notifications)?;
    Ok(())
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut body = String::new();
    io::stdin().read_to_string(&mut body)?;
    let replay: Replay = serde_json::from_str(&body)?;
    let config = Config::load(&replay.config)?;
    let mut engine = Engine::open(&replay.database, config.clone())?;
    let mut results = Vec::<Value>::new();
    for s in replay.samples {
        if s.restart {
            drop(engine);
            engine = Engine::open(&replay.database, config.clone())?;
        }
        if s.kind == "session" {
            session_sample(&mut engine, &s)?;
            results.push(json!({"processed":true}));
            continue;
        }
        if s.kind == "health" {
            let result = engine.feed_health(
                &s.symbol,
                s.good.unwrap_or(false),
                s.stamp,
                s.source.as_deref().unwrap_or("okx-spot"),
                s.error_type
                    .as_deref()
                    .unwrap_or("数据缺失、过期或校验失败"),
                s.data_notifications,
            );
            results.push(match result {
                Ok(v) => json!({"emitted": v}),
                Err(e) => json!({"error": e.to_string()}),
            });
            continue;
        }
        if s.kind == "price" {
            let instrument = Instrument::new(
                "okx".into(),
                s.symbol.clone(),
                s.symbol.replace('/', "-"),
                MarketKind::Spot,
                s.symbol.split('/').next().unwrap().into(),
                "USDT".into(),
                None,
                None,
            )?;
            let level = Level::new(decimal(&s.value)?, decimal("100")?)?;
            let book = OrderBook::new(
                instrument,
                vec![level.clone()],
                vec![level],
                Some(s.stamp),
                s.stamp,
                "offline".into(),
            )?;
            results.push(
                match engine.record_price(&book, s.stamp, s.data_notifications) {
                    Ok(v) => json!({"events":v}),
                    Err(_) => json!({"error":"rejected"}),
                },
            );
            continue;
        }
        if s.stale {
            engine.invalidate(&s.kind, &s.symbol, s.stamp)?;
            results.push(json!({"stale":true}));
            continue;
        }
        let rule = match s.kind.as_str() {
            "basis" => config.basis.clone().unwrap(),
            "funding" => config.funding.clone().unwrap(),
            "stablecoin" => config.stablecoin.clone().unwrap(),
            "usde" => {
                let u = config.usde.as_ref().unwrap();
                MetricRule {
                    threshold: u.threshold.clone(),
                    recovery: u.recovery.clone(),
                    confirm_ms: u.confirm_ms,
                    max_gap_ms: Some(u.max_gap_ms),
                    max_skew_ms: Some(u.max_skew_ms),
                    min_depth_usd: Some(u.min_depth_usd.clone()),
                    min_depth_usdt: None,
                }
            }
            _ => return Err("unsupported replay kind".into()),
        };
        let value = decimal(&s.value)?;
        let result = engine.record_metric(
            Observation {
                kind: &s.kind,
                symbol: &s.symbol,
                value: &value,
                stamp: s.stamp,
                context: &s.context,
                source: "offline-replay",
                evidence: json!({"fixture":"metric"}),
                versions: &s.versions,
            },
            &rule,
        );
        results.push(match result {
            Ok(v) => json!({"events":i32::from(v)}),
            Err(_) => json!({"error":"rejected"}),
        });
    }
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}
