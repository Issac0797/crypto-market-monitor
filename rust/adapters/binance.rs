//! Binance spot and USD-M public snapshots through fixed official HTTP endpoints.
//! This mirrors `crypto_market_monitor.adapters.binance` without credentials or SDKs.
use crate::models::{DataError, decimal};
use crate::public_api::{PublicApi, Result, now_ms};
use bigdecimal::BigDecimal;
use serde_json::Value;

fn invalid() -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(DataError("malformed Binance public response"))
}

fn dec(value: &Value) -> Result<BigDecimal> {
    if let Some(text) = value.as_str() {
        decimal(text).map_err(|_| invalid())
    } else if value.is_number() {
        decimal(&value.to_string()).map_err(|_| invalid())
    } else {
        Err(invalid())
    }
}

fn positive_int(value: &Value) -> Result<i64> {
    let parsed = if let Some(text) = value.as_str() {
        text.parse::<i64>().map_err(|_| invalid())?
    } else {
        value.as_i64().ok_or_else(invalid)?
    };
    if parsed <= 0 {
        return Err(invalid());
    }
    Ok(parsed)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Quote {
    pub symbol: String,
    pub bid: BigDecimal,
    pub ask: BigDecimal,
    pub source_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Funding {
    pub rate: BigDecimal,
    pub source_ms: i64,
    pub settlement_ms: i64,
    pub interval_ms: i64,
    pub mark_price: BigDecimal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub asset: String,
    pub spot: Quote,
    pub perpetual: Quote,
    pub funding: Funding,
    pub collected_ms: i64,
    pub mark_timestamp_ms: i64,
}

pub fn normalize(
    spot: &Value,
    swap: &Value,
    premium: &Value,
    funding_info: &Value,
    collected_ms: i64,
    asset: &str,
) -> Result<Snapshot> {
    if !["BTC", "ETH"].contains(&asset) {
        return Err(invalid());
    }
    let native = format!("{asset}USDT");
    if [&spot["symbol"], &swap["symbol"], &premium["symbol"]]
        .iter()
        .any(|v| v.as_str() != Some(native.as_str()))
    {
        return Err(invalid());
    }
    let rows = funding_info.as_array().ok_or_else(invalid)?;
    let adjusted: Vec<&Value> = rows
        .iter()
        .filter(|row| row["symbol"].as_str() == Some(native.as_str()))
        .collect();
    if adjusted.len() > 1 {
        return Err(invalid());
    }
    let interval_hours = if let Some(row) = adjusted.first() {
        positive_int(&row["fundingIntervalHours"])?
    } else {
        8
    };
    let timestamp = positive_int(&premium["time"])?;
    Ok(Snapshot {
        asset: asset.to_owned(),
        spot: Quote {
            symbol: format!("{asset}/USDT"),
            bid: dec(&spot["bidPrice"])?,
            ask: dec(&spot["askPrice"])?,
            source_ms: positive_int(&spot["closeTime"])?,
        },
        perpetual: Quote {
            symbol: format!("{asset}/USDT:USDT"),
            bid: dec(&swap["bidPrice"])?,
            ask: dec(&swap["askPrice"])?,
            source_ms: positive_int(&swap["time"])?,
        },
        funding: Funding {
            rate: dec(&premium["lastFundingRate"])?,
            source_ms: timestamp,
            settlement_ms: positive_int(&premium["nextFundingTime"])?,
            interval_ms: interval_hours * 3_600_000,
            mark_price: dec(&premium["markPrice"])?,
        },
        collected_ms,
        mark_timestamp_ms: timestamp,
    })
}

pub struct BinancePublicData {
    api: PublicApi,
    asset: String,
}

impl BinancePublicData {
    pub fn new(api: PublicApi, asset: &str) -> Result<Self> {
        if !["BTC", "ETH"].contains(&asset) {
            return Err(invalid());
        }
        Ok(Self {
            api,
            asset: asset.to_owned(),
        })
    }

    pub async fn fetch_snapshot(&self) -> Result<Snapshot> {
        let symbol = format!("{}USDT", self.asset);
        let spot = self
            .api
            .get(
                "https://api.binance.com/api/v3/ticker/24hr",
                &[("symbol", symbol.as_str())],
            )
            .await?;
        let swap = self
            .api
            .get(
                "https://fapi.binance.com/fapi/v1/ticker/bookTicker",
                &[("symbol", symbol.as_str())],
            )
            .await?;
        let premium = self
            .api
            .get(
                "https://fapi.binance.com/fapi/v1/premiumIndex",
                &[("symbol", symbol.as_str())],
            )
            .await?;
        let funding_info = self
            .api
            .get("https://fapi.binance.com/fapi/v1/fundingInfo", &[])
            .await?;
        normalize(&spot, &swap, &premium, &funding_info, now_ms(), &self.asset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_binance_payload_and_defaults_eight_hour_interval() {
        let spot = json!({
            "symbol": "BTCUSDT",
            "bidPrice": "64000.10",
            "askPrice": "64000.20",
            "closeTime": 1700000001000_i64
        });
        let swap = json!({
            "symbol": "BTCUSDT",
            "bidPrice": "64001.00",
            "askPrice": "64001.10",
            "time": 1700000002000_i64
        });
        let premium = json!({
            "symbol": "BTCUSDT",
            "lastFundingRate": "0.0001",
            "time": 1700000003000_i64,
            "nextFundingTime": 1700006400000_i64,
            "markPrice": "64000.50"
        });
        let snapshot = normalize(&spot, &swap, &premium, &json!([]), 1700000004000, "BTC").unwrap();
        assert_eq!(snapshot.spot.symbol, "BTC/USDT");
        assert_eq!(snapshot.spot.source_ms, 1700000001000);
        assert_eq!(snapshot.perpetual.symbol, "BTC/USDT:USDT");
        assert_eq!(snapshot.funding.interval_ms, 8 * 3_600_000);
        assert_eq!(snapshot.funding.source_ms, 1700000003000);
        assert_eq!(snapshot.funding.mark_price, decimal("64000.50").unwrap());
        assert_eq!(snapshot.mark_timestamp_ms, 1700000003000);
    }

    #[test]
    fn rejects_unexpected_binance_identity() {
        let spot = json!({"symbol": "ETHUSDT", "bidPrice": "1", "askPrice": "2", "closeTime": 3});
        let swap = json!({"symbol": "ETHUSDT", "bidPrice": "1", "askPrice": "2", "time": 3});
        let premium = json!({
            "symbol": "ETHUSDT",
            "lastFundingRate": "0",
            "time": 3,
            "nextFundingTime": 4,
            "markPrice": "1"
        });
        assert!(normalize(&spot, &swap, &premium, &json!([]), 1, "BTC").is_err());
        assert!(normalize(&spot, &swap, &premium, &json!([]), 1, "DOGE").is_err());
    }
}
