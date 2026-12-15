//! Independent data quality gates feeding the transactional engine.
use crate::config::MetricRule;
use crate::decimal_math::PythonDecimal;
use crate::engine::{Engine, Observation};
use crate::feeds::Snapshot;
use crate::metrics;
use crate::models::{OrderBook, decimal};
use crate::store::StoreResult;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

// Persistence errors must escape data-quality fallback handling.
#[derive(Debug)]
struct PersistenceFailure(Box<dyn std::error::Error>);
impl std::fmt::Display for PersistenceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "persistence failed: {}", self.0)
    }
}
impl std::error::Error for PersistenceFailure {}
fn persistence(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    Box::new(PersistenceFailure(error))
}
fn data_result<T>(result: StoreResult<T>) -> StoreResult<StoreResult<T>> {
    match result {
        Err(e) if e.is::<PersistenceFailure>() || e.is::<rusqlite::Error>() => Err(e),
        other => Ok(other),
    }
}
fn book<'a>(s: &'a Snapshot, venue: &str, symbol: &str) -> StoreResult<&'a OrderBook> {
    if s.errors.contains_key(&format!("{venue}:{symbol}")) {
        return Err("public feed unavailable or invalid".into());
    }
    s.books
        .get(&format!("{venue}:{symbol}"))
        .ok_or_else(|| "missing public book".into())
}
fn version(b: &OrderBook) -> StoreResult<(String, i64, String)> {
    let levels = [b.bids(), b.asks()].map(|side| {
        side.iter()
            .map(|v| {
                [
                    v.price().python_normalized(),
                    v.quantity().python_normalized(),
                ]
            })
            .collect::<Vec<_>>()
    });
    Ok((
        b.instrument().key(),
        b.source_ms().ok_or("missing source time")?,
        format!("{:x}", Sha256::digest(serde_json::to_vec(&levels)?)),
    ))
}
pub fn process(
    engine: &mut Engine,
    s: &Snapshot,
    now: i64,
    data_notifications: bool,
) -> StoreResult<Value> {
    let c = engine.config.clone();
    let mut valid = Vec::new();
    let mut basis = Map::new();
    let mut funding = Map::new();
    let mut stable = Map::new();
    let mut stable_details = Map::new();
    for symbol in &c.symbols {
        let spot_good = (|| -> StoreResult<()> {
            let b = book(s, "okx", symbol)?;
            b.validate_at(now, c.max_age_ms)?;
            engine.record_price(b, now, data_notifications)?;
            valid.push(symbol.clone());
            Ok(())
        })()
        .is_ok();
        if !spot_good {
            engine.invalidate_price(symbol, now)?;
        }
        let spot_error = s
            .errors
            .get(&format!("okx:{symbol}"))
            .cloned()
            .unwrap_or_else(|| "missing_or_invalid_quote".into());
        engine.feed_health(
            symbol,
            spot_good,
            now,
            "okx-spot",
            &spot_error,
            data_notifications,
        )?;
        if let Some(rule) = &c.basis {
            let result = (|| -> StoreResult<()> {
                let (spot, perp) = (
                    book(s, "okx", symbol)?,
                    book(s, "okx", &format!("{symbol}:USDT"))?,
                );
                let value = metrics::basis(
                    spot,
                    perp,
                    now,
                    c.max_age_ms,
                    rule.max_skew_ms.unwrap_or(10000),
                    &decimal(rule.min_depth_usdt.as_deref().unwrap_or("1000"))?,
                )?;
                let context = format!(
                    "{}|{}|{}",
                    spot.instrument().key(),
                    perp.instrument().key(),
                    perp.instrument()
                        .contract_size()
                        .ok_or("missing contract size")?
                );
                engine.record_metric(Observation{kind:"basis",symbol,value:&value,stamp:spot.source_ms().unwrap().min(perp.source_ms().unwrap()),context:&context,
                    source:"okx-public",evidence:json!({"spot_mid_usdt":metrics::midpoint(spot)?.python_string(),"perp_mid_usdt":metrics::midpoint(perp)?.python_string(),
                        "spot_source_ms":spot.source_ms(),"perp_source_ms":perp.source_ms(),
                        "minimum_side_depth_usdt":metrics::depth(spot,&1.into(),&0.into())?.min(metrics::depth(perp,&1.into(),&0.into())?).python_string(),
                        "note":"永续/现货中价基差，未扣费用，不是可实现套利收益"}),versions:&[]},rule).map_err(persistence)?;
                Ok(())
            })();
            let result = data_result(result)?;
            if result.is_err() {
                engine.invalidate("basis", symbol, now)?;
            }
            basis.insert(
                symbol.clone(),
                json!(if result.is_ok() {
                    "fresh"
                } else {
                    "unavailable"
                }),
            );
            let basis_error = if result.is_ok() {
                String::new()
            } else {
                let spot = s
                    .errors
                    .get(&format!("okx:{symbol}"))
                    .cloned()
                    .unwrap_or_else(|| "missing_or_invalid_quote".into());
                let perpetual = s
                    .errors
                    .get(&format!("okx:{symbol}:USDT"))
                    .cloned()
                    .unwrap_or_else(|| "missing_or_invalid_quote".into());
                format!("spot={spot}; perpetual={perpetual}")
            };
            engine.feed_health(
                &format!("basis:{symbol}"),
                result.is_ok(),
                now,
                "okx-public",
                &basis_error,
                data_notifications,
            )?;
        }
        if let Some(rule) = &c.funding {
            let perp = format!("{symbol}:USDT");
            if let Some(f) = s.funding.get(&perp) {
                let age = now - f.source_ms;
                let ordered = f.source_ms <= f.received_ms && f.received_ms <= now;
                if !s.errors.contains_key(&format!("funding:{perp}"))
                    && age > c.max_age_ms
                    && age <= rule.max_gap_ms.unwrap_or(c.max_gap_ms)
                    && ordered
                    && f.settlement_ms > now
                    && f.interval_ms > 0
                {
                    engine.feed_health(
                        &format!("funding:{perp}"),
                        true,
                        now,
                        "okx-perpetual",
                        "",
                        data_notifications,
                    )?;
                    funding.insert(
                        perp,
                        json!({"status":"waiting_for_fresh_publication","source_ms":f.source_ms,
                            "received_ms":f.received_ms,"raw_rate":f.rate.python_string(),
                            "interval_ms":f.interval_ms,"next_settlement_ms":f.settlement_ms}),
                    );
                    continue;
                }
            }
            let result = (|| -> StoreResult<Value> {
                if s.errors.contains_key(&format!("funding:{perp}")) {
                    return Err("funding unavailable or invalid".into());
                }
                let f = s.funding.get(&perp).ok_or("missing funding")?;
                let value = metrics::funding(
                    &f.rate,
                    f.source_ms,
                    f.received_ms,
                    f.settlement_ms,
                    f.interval_ms,
                    now,
                    c.max_age_ms,
                )?;
                let i = book(s, "okx", &perp)?.instrument();
                let context = format!("{}|{}", i.key(), f.interval_ms);
                engine.record_metric(Observation{kind:"funding",symbol:&perp,value:&value,stamp:f.source_ms,context:&context,
                    source:"okx-public",evidence:json!({"next_settlement_ms":f.settlement_ms,"raw_rate_percent":crate::decimal_math::mul(&f.rate,&100.into()).python_string(),
                        "actual_interval_hours":crate::decimal_math::div(&f.interval_ms.into(),&3600000.into())?.python_string(),
                        "positive_rate":if f.rate>=0 {"多头支付空头"} else {"空头支付多头"},
                        "note":"当前资金费预估；8小时线性等效仅用于比较，不是已结算或保证收益"}),versions:&[]},rule).map_err(persistence)?;
                Ok(
                    json!({"status":"fresh","source_ms":f.source_ms,"received_ms":f.received_ms,
                        "raw_rate":f.rate.python_string(),"interval_ms":f.interval_ms,
                        "next_settlement_ms":f.settlement_ms}),
                )
            })();
            let result = data_result(result)?;
            if result.is_err() {
                engine.invalidate("funding", &perp, now)?;
            }
            let funding_good = result.is_ok();
            let funding_error = s
                .errors
                .get(&format!("funding:{perp}"))
                .cloned()
                .unwrap_or_else(|| "missing_or_expired_funding_publication".into());
            engine.feed_health(
                &format!("funding:{perp}"),
                funding_good,
                now,
                "okx-perpetual",
                &funding_error,
                data_notifications,
            )?;
            funding.insert(
                perp,
                result.unwrap_or_else(|_| json!({"status":"unavailable"})),
            );
        }
    }
    if let Some(rule) = &c.stablecoin {
        for symbol in ["USDT/USD", "USDC/USD"] {
            let previous: Option<String> = engine
                .store
                .connection
                .query_row(
                    "SELECT context FROM derivative_state WHERE kind='stablecoin' AND symbol=?",
                    [symbol],
                    |r| r.get(0),
                )
                .optional()?;
            let venues = if previous.as_ref().is_some_and(|v| v.starts_with("kraken:")) {
                ["kraken", "bitstamp"]
            } else {
                ["bitstamp", "kraken"]
            };
            let mut good = false;
            let mut used_venue = "bitstamp";
            let mut used_source_ms = 0;
            for venue in venues {
                let result = (|| -> StoreResult<()> {
                    let b = book(s, venue, symbol)?;
                    used_source_ms = b.source_ms().ok_or("missing source time")?;
                    let value = metrics::stablecoin(
                        b,
                        now,
                        c.max_age_ms,
                        &decimal(rule.min_depth_usd.as_deref().unwrap_or("1000"))?,
                        &decimal(&rule.recovery)?,
                        c.reliability.as_ref().is_some_and(|p| p.usdc_fallback),
                    )?;
                    engine.record_metric(Observation{kind:"stablecoin",symbol,value:&value,stamp:b.source_ms().unwrap(),context:&b.instrument().key(),source:&format!("{venue}-public"),
                        evidence:json!({"bid_usd":b.bids()[0].price().python_string(),"ask_usd":b.asks()[0].price().python_string(),"mid_usd":metrics::midpoint(b)?.python_string(),
                            "minimum_side_depth_usd":metrics::depth(b,&1.into(),&0.into())?.python_string(),
                            "note":format!("{venue}单所美元盘口偏离观察，非全市场脱锚定论；无多源确认")}),versions:&[]},rule).map_err(persistence)?;
                    Ok(())
                })();
                let result = data_result(result)?;
                if result.is_ok() {
                    good = true;
                    used_venue = venue;
                    break;
                }
            }
            if !good {
                engine.invalidate("stablecoin", symbol, now)?;
            }
            stable.insert(
                symbol.into(),
                json!(if good { "fresh" } else { "unavailable" }),
            );
            let stable_error = s
                .errors
                .get(&format!("bitstamp:{symbol}"))
                .or_else(|| s.errors.get(&format!("kraken:{symbol}")))
                .cloned()
                .unwrap_or_else(|| "missing_quote".into());
            let stable_source = if good {
                format!("{used_venue}-public")
            } else if symbol == "USDC/USD"
                && c.reliability.as_ref().is_some_and(|p| p.usdc_fallback)
            {
                "bitstamp / kraken".into()
            } else {
                "bitstamp-public".into()
            };
            if good {
                stable_details.insert(
                    symbol.into(),
                    json!({"source":stable_source,"source_ms":used_source_ms,"age_ms":now-used_source_ms}),
                );
            } else {
                stable_details.insert(symbol.into(), json!({"reason":stable_error}));
            }
            engine.feed_health(
                &format!("stablecoin:{symbol}"),
                good,
                now,
                &stable_source,
                &stable_error,
                data_notifications,
            )?;
        }
    }
    let mut usde = json!({"status":"disabled"});
    if let Some(u) = &c.usde {
        let result = (|| -> StoreResult<Value> {
            let bounds = metrics::UsdeBounds {
                max_age_ms: u.max_age_ms,
                max_skew_ms: u.max_skew_ms,
                max_spread: decimal(&u.max_spread)?,
                minimum_depth_usd: decimal(&u.min_depth_usd)?,
                reference_usd: decimal(&u.reference_usd)?,
            };
            let prior: Option<String> = engine
                .store
                .connection
                .query_row(
                    "SELECT context FROM derivative_state WHERE kind='usde' AND symbol='USDE/USD'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let direct = || -> StoreResult<_> {
                let b = book(s, "kraken", "USDE/USD")?;
                Ok((
                    metrics::usde_direct(b, now, &bounds)?,
                    vec![version(b)?],
                    "kraken".to_owned(),
                    json!({"direct_source_ms":b.source_ms()}),
                ))
            };
            let cross = || -> StoreResult<_> {
                if !u.fallback {
                    return Err("fallback disabled".into());
                }
                let b = book(s, &u.cross_venue, &u.cross_symbol)?;
                let conversion = book(s, "bitstamp", "USDT/USD")?;
                Ok((
                    metrics::usde_cross(b, conversion, &u.cross_venue, now, &bounds)?,
                    vec![version(b)?, version(conversion)?],
                    format!("{} × bitstamp", u.cross_venue),
                    json!({"cross_source_ms":b.source_ms(),"conversion_source_ms":conversion.source_ms()}),
                ))
            };
            let (q, versions, source, stamps) = if prior.as_ref().is_some_and(|p| p.contains('*')) {
                cross().or_else(|_| direct())?
            } else {
                direct().or_else(|_| cross())?
            };
            let rule = MetricRule {
                threshold: u.threshold.clone(),
                recovery: u.recovery.clone(),
                confirm_ms: u.confirm_ms,
                max_gap_ms: Some(u.max_gap_ms),
                max_skew_ms: Some(u.max_skew_ms),
                min_depth_usd: Some(u.min_depth_usd.clone()),
                min_depth_usdt: None,
            };
            let mut evidence = json!({"bid_usd":q.bid.python_string(),"ask_usd":q.ask.python_string(),"quote_route":q.context,"reference_usd":u.reference_usd,
                "mid_usd":crate::decimal_math::div(&crate::decimal_math::add(&q.bid,&q.ask),&2.into())?.python_string(),
                "note":"USDe美元参考报价；单所/交叉观察，非全市场定论"});
            evidence
                .as_object_mut()
                .unwrap()
                .extend(stamps.as_object().unwrap().clone());
            engine
                .record_metric(
                    Observation {
                        kind: "usde",
                        symbol: "USDE/USD",
                        value: &q.value,
                        stamp: q.source_ms,
                        context: &q.context,
                        source: &source,
                        evidence,
                        versions: &versions,
                    },
                    &rule,
                )
                .map_err(persistence)?;
            Ok(json!({"status":"fresh","source":source,"source_ms":q.source_ms,"route":q.context}))
        })();
        let result = data_result(result)?;
        if result.is_err() {
            engine.invalidate("usde", "USDE/USD", now)?;
        }
        let usde_good = result.is_ok();
        let usde_source = result
            .as_ref()
            .ok()
            .and_then(|v| v["source"].as_str())
            .unwrap_or("kraken / bybit / bitstamp");
        let usde_error = result
            .as_ref()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        engine.feed_health(
            "usde:USDE/USD",
            usde_good,
            now,
            usde_source,
            &usde_error,
            data_notifications,
        )?;
        usde = result.unwrap_or_else(|_| json!({"status":"unavailable"}));
    }
    let derivatives = engine.derivative_summary()?;
    let good = valid.len() == c.symbols.len()
        && basis.values().all(|v| v == "fresh")
        && funding.values().all(|v| v["status"] == "fresh")
        && stable.values().all(|v| v == "fresh")
        && ["fresh", "disabled"].iter().any(|v| usde["status"] == *v);
    engine.prune(now)?;
    Ok(
        json!({"runtime":"rust","updated_ms":now,"status":if good{"sampling"}else{"sampling_partial"},"valid_symbols":valid,
        "basis_feed":basis,"funding_feed":funding,"stablecoin_feed":stable,"stablecoin_details":stable_details,
        "usde_feed":usde,"derivatives":derivatives,"config_sha256":c.fingerprint,"live_execution":false}),
    )
}
use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::models::{Instrument, Level, MarketKind};
    use crate::public_api::Funding;
    use std::path::Path;
    #[test]
    fn storage_failure_escapes_sampling_fallback() {
        let config = Config::parse(include_bytes!("../config/bot-phase4.toml")).unwrap();
        let mut engine = Engine::open(Path::new(":memory:"), config).unwrap();
        let mut s = Snapshot::default();
        let i = Instrument::new(
            "bitstamp".into(),
            "USDT/USD".into(),
            "usdtusd".into(),
            MarketKind::Spot,
            "USDT".into(),
            "USD".into(),
            None,
            None,
        )
        .unwrap();
        let b = OrderBook::new(
            i,
            vec![Level::new(decimal("0.99").unwrap(), 10000.into()).unwrap()],
            vec![Level::new(decimal("0.991").unwrap(), 10000.into()).unwrap()],
            Some(100000),
            100000,
            "rest".into(),
        )
        .unwrap();
        s.books.insert("bitstamp:USDT/USD".into(), b);
        engine.store.connection.execute_batch("CREATE TRIGGER reject_metric BEFORE INSERT ON derivative_state BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap();
        let error = process(&mut engine, &s, 100000, false).unwrap_err();
        assert!(error.is::<PersistenceFailure>());
        s.errors
            .insert("bitstamp:USDT/USD".into(), "disconnected".into());
        assert!(book(&s, "bitstamp", "USDT/USD").is_err());
    }
    #[test]
    fn stale_funding_waits_for_fresh_publication_without_feeding_risk_state() {
        let config = Config::parse(include_bytes!("../config/bot-phase4.toml")).unwrap();
        let mut engine = Engine::open(Path::new(":memory:"), config).unwrap();
        let now = 1800000000000_i64;
        let mut snapshot = Snapshot::default();
        snapshot.funding.insert(
            "BTC/USDT:USDT".into(),
            Funding {
                rate: bigdecimal::BigDecimal::from(0),
                source_ms: now - 60000,
                received_ms: now - 59000,
                settlement_ms: now + 3600000,
                interval_ms: 28800000,
            },
        );
        let report = process(&mut engine, &snapshot, now, true).unwrap();
        assert_eq!(
            report["funding_feed"]["BTC/USDT:USDT"]["status"],
            "waiting_for_fresh_publication"
        );
        let derivatives = engine.derivative_summary().unwrap();
        assert!(derivatives.get("funding:BTC/USDT:USDT").is_none());
    }
}
