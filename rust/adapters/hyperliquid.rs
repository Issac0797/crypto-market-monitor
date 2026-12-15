//! Hyperliquid public order book adapter with explicit source timestamps.
//! The official current-funding endpoint has no native publication timestamp, so this
//! adapter intentionally refuses to invent one (matching the Python reference).
use crate::models::{DataError, Instrument, Level, MarketKind, OrderBook, decimal};
use crate::public_api::{PublicApi, Result, now_ms};
use bigdecimal::BigDecimal;
use serde_json::Value;

fn invalid() -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(DataError("malformed Hyperliquid public response"))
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

pub fn instrument(coin: &str) -> Result<Instrument> {
    if coin.trim().is_empty() || coin.len() > 32 {
        return Err(invalid());
    }
    Instrument::new(
        "hyperliquid".into(),
        format!("{coin}/USDC:USDC"),
        coin.into(),
        MarketKind::Perpetual,
        coin.into(),
        "USDC".into(),
        Some("USDC".into()),
        Some(BigDecimal::from(1)),
    )
    .map_err(|_| invalid())
}

fn levels(value: &Value, side: usize) -> Result<Vec<Level>> {
    let rows = value
        .as_array()
        .and_then(|v| v.get(side))
        .and_then(|v| v.as_array())
        .ok_or_else(invalid)?;
    rows.iter()
        .map(|row| Level::new(dec(&row["px"])?, dec(&row["sz"])?).map_err(|_| invalid()))
        .collect()
}

pub fn normalize_book(coin: &str, row: &Value, now: i64) -> Result<OrderBook> {
    if row["coin"].as_str() != Some(coin) {
        return Err(invalid());
    }
    let source_ms = row["time"].as_i64().ok_or_else(invalid)?;
    if source_ms <= 0 {
        return Err(invalid());
    }
    OrderBook::new(
        instrument(coin)?,
        levels(&row["levels"], 0)?,
        levels(&row["levels"], 1)?,
        Some(source_ms),
        now,
        "native:hyperliquid:rest".into(),
    )
    .map_err(|_| invalid())
}

pub struct HyperliquidPublicData {
    api: PublicApi,
}

impl HyperliquidPublicData {
    pub fn new(api: PublicApi) -> Self {
        Self { api }
    }

    pub async fn fetch_book(&self, coin: &str) -> Result<OrderBook> {
        let row = self
            .api
            .get(
                "https://api.hyperliquid.xyz/info",
                &[("type", "l2Book"), ("coin", coin)],
            )
            .await?;
        normalize_book(coin, &row, now_ms())
    }

    pub fn fetch_funding(&self) -> Result<()> {
        Err(Box::new(DataError(
            "Hyperliquid current funding source timestamp unavailable",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_hyperliquid_book_with_source_time() {
        let row = json!({
            "coin": "BTC",
            "time": 1700000000000_i64,
            "levels": [
                [{"px": "64000.10", "sz": "1.5"}, {"px": "63900.00", "sz": "2.0"}],
                [{"px": "64001.10", "sz": "1.25"}]
            ]
        });
        let book = normalize_book("BTC", &row, 1700000001000).unwrap();
        assert_eq!(book.instrument().venue(), "hyperliquid");
        assert_eq!(book.instrument().symbol(), "BTC/USDC:USDC");
        assert_eq!(book.source_ms(), Some(1700000000000));
        assert_eq!(book.bids().len(), 2);
        assert_eq!(book.asks().len(), 1);
        assert_eq!(book.provenance(), "native:hyperliquid:rest");
    }

    #[test]
    fn refuses_funding_without_a_source_timestamp() {
        let api = PublicApi::new().unwrap();
        let data = HyperliquidPublicData::new(api);
        assert!(data.fetch_funding().is_err());
    }
}
