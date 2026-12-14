//! Offline "signal to delivered notification" latency benchmark for the native core.
//! Uses the same deterministic producer/delivery path as the Python reference with an
//! injected delivery outcome, so no real Telegram or network transport is exercised.
use crypto_market_monitor::{
    config::Config,
    engine::Engine,
    models::{Instrument, Level, MarketKind, OrderBook, decimal},
    telegram::{DeliveryOutcome, deliver_once_with},
};
use rusqlite::params;
use serde::Deserialize;
use std::{
    io::{self, Read},
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
struct Input {
    config: PathBuf,
    database: PathBuf,
    iterations: usize,
    warmup: usize,
}

fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_millis() as i64
}

fn prepare(engine: &mut Engine, base_ms: i64) -> Result<(), Box<dyn std::error::Error>> {
    let db = engine.connection();
    db.execute_batch(
        "DELETE FROM notification_outbox;
         DELETE FROM risk_samples;
         DELETE FROM risk_state;
         DELETE FROM bot_b_price_warmup;
         DELETE FROM bot_b_feed_recovery;
         DELETE FROM risk_health;
         INSERT OR REPLACE INTO notification_meta VALUES ('next_send_ms','0');
         INSERT OR REPLACE INTO notification_meta VALUES ('delivery_lease_ms','0');",
    )?;
    db.execute(
        "INSERT INTO risk_samples VALUES ('BTC/USDT',?, '100')",
        params![base_ms],
    )?;
    Ok(())
}

fn book(stamp: i64) -> Result<OrderBook, Box<dyn std::error::Error>> {
    let instrument = Instrument::new(
        "okx".into(),
        "BTC/USDT".into(),
        "BTC-USDT".into(),
        MarketKind::Spot,
        "BTC".into(),
        "USDT".into(),
        None,
        None,
    )?;
    let bids = vec![Level::new(decimal("100.5")?, decimal("1")?)?];
    let asks = vec![Level::new(decimal("101.5")?, decimal("1")?)?];
    Ok(OrderBook::new(
        instrument,
        bids,
        asks,
        Some(stamp),
        stamp,
        "benchmark".into(),
    )?)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let input: Input = serde_json::from_str(&input)?;
    let config = Config::load(&input.config)?;
    let policy = config.reliability.clone().unwrap_or_default();
    let mut engine = Engine::open(&input.database, config.clone())?;
    let window_ms = config.rules[0].window_ms;
    let total = input.warmup + input.iterations;
    let mut latency_ns = Vec::with_capacity(input.iterations);
    let mut emitted = Vec::with_capacity(input.iterations);

    for index in 0..total {
        let signal_ms = epoch_ms();
        let warm_now = signal_ms - config.confirm_ms - 1000;
        let base_ms = warm_now - window_ms - 100;
        prepare(&mut engine, base_ms)?;
        engine.record_price(&book(warm_now)?, warm_now, true)?;

        let started = Instant::now();
        engine.record_price(&book(signal_ms)?, signal_ms, true)?;
        let delivered = {
            let db = engine.connection();
            deliver_once_with(db, &policy, signal_ms, DeliveryOutcome::Delivered)?
        };
        let elapsed = started.elapsed().as_nanos() as u64;

        if index >= input.warmup {
            latency_ns.push(elapsed);
            emitted.push(delivered);
        }
    }

    println!(
        "{}",
        serde_json::json!({
            "latency_ns": latency_ns,
            "emitted": emitted,
        })
    );
    Ok(())
}
