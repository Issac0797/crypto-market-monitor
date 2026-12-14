//! Immutable normalized values. Receipt time never replaces source time.
use bigdecimal::BigDecimal;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataError(pub &'static str);

impl std::fmt::Display for DataError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for DataError {}

pub type Result<T> = std::result::Result<T, DataError>;

/// No float conversion, non-finite values, or unbounded decimal exponents.
pub fn decimal(value: &str) -> Result<BigDecimal> {
    if value.len() > 256 {
        return Err(DataError("decimal input too large"));
    }
    let result = BigDecimal::from_str(value).map_err(|_| DataError("invalid decimal"))?;
    let (_, scale) = result.as_bigint_and_exponent();
    if !(-256..=256).contains(&scale) {
        return Err(DataError("decimal exponent out of bounds"));
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketKind {
    Spot,
    Perpetual,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instrument {
    venue: String,
    symbol: String,
    native_id: String,
    kind: MarketKind,
    base: String,
    quote: String,
    settlement: Option<String>,
    contract_size: Option<BigDecimal>,
}

impl Instrument {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        venue: String,
        symbol: String,
        native_id: String,
        kind: MarketKind,
        base: String,
        quote: String,
        settlement: Option<String>,
        contract_size: Option<BigDecimal>,
    ) -> Result<Self> {
        if [&venue, &symbol, &native_id, &base, &quote]
            .iter()
            .any(|v| v.trim().is_empty())
        {
            return Err(DataError("complete instrument identity required"));
        }
        match kind {
            MarketKind::Perpetual
                if settlement.as_ref().is_none_or(|s| s.trim().is_empty())
                    || contract_size
                        .as_ref()
                        .is_none_or(|v| v <= &BigDecimal::from(0)) =>
            {
                return Err(DataError(
                    "perpetual settlement and positive contract size required",
                ));
            }
            MarketKind::Spot if settlement.is_some() || contract_size.is_some() => {
                return Err(DataError("derivative fields on spot instrument"));
            }
            _ => {}
        }
        Ok(Self {
            venue,
            symbol,
            native_id,
            kind,
            base,
            quote,
            settlement,
            contract_size,
        })
    }
    pub fn venue(&self) -> &str {
        &self.venue
    }
    pub fn symbol(&self) -> &str {
        &self.symbol
    }
    pub fn native_id(&self) -> &str {
        &self.native_id
    }
    pub fn kind(&self) -> MarketKind {
        self.kind
    }
    pub fn base(&self) -> &str {
        &self.base
    }
    pub fn quote(&self) -> &str {
        &self.quote
    }
    pub fn settlement(&self) -> Option<&str> {
        self.settlement.as_deref()
    }
    pub fn contract_size(&self) -> Option<&BigDecimal> {
        self.contract_size.as_ref()
    }
    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.venue,
            match self.kind {
                MarketKind::Spot => "spot",
                MarketKind::Perpetual => "perpetual",
            },
            self.native_id
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Level {
    price: BigDecimal,
    quantity: BigDecimal,
}
impl Level {
    pub fn new(price: BigDecimal, quantity: BigDecimal) -> Result<Self> {
        if price <= 0 || quantity <= 0 {
            return Err(DataError("positive price and quantity required"));
        }
        Ok(Self { price, quantity })
    }
    pub fn price(&self) -> &BigDecimal {
        &self.price
    }
    pub fn quantity(&self) -> &BigDecimal {
        &self.quantity
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderBook {
    instrument: Instrument,
    bids: Box<[Level]>,
    asks: Box<[Level]>,
    source_ms: Option<i64>,
    received_ms: i64,
    provenance: String,
}

pub fn validate_times(source: i64, received: i64, now: i64, max_age: i64) -> Result<()> {
    if source <= 0
        || received <= 0
        || now <= 0
        || max_age <= 0
        || source > received
        || received > now
        || now - source > max_age
        || now - received > max_age
    {
        return Err(DataError("future, stale, or malformed timestamp"));
    }
    Ok(())
}

impl OrderBook {
    pub fn new(
        instrument: Instrument,
        bids: Vec<Level>,
        asks: Vec<Level>,
        source_ms: Option<i64>,
        received_ms: i64,
        provenance: String,
    ) -> Result<Self> {
        if received_ms <= 0
            || source_ms.is_some_and(|v| v <= 0)
            || provenance.is_empty()
            || bids.is_empty()
            || asks.is_empty()
        {
            return Err(DataError(
                "two sided book, provenance, and timestamps required",
            ));
        }
        if bids.windows(2).any(|v| v[0].price <= v[1].price)
            || asks.windows(2).any(|v| v[0].price >= v[1].price)
            || bids[0].price > asks[0].price
        {
            return Err(DataError("crossed, unordered, or duplicate book"));
        }
        Ok(Self {
            instrument,
            bids: bids.into_boxed_slice(),
            asks: asks.into_boxed_slice(),
            source_ms,
            received_ms,
            provenance,
        })
    }
    pub fn validate_at(&self, now: i64, max_age: i64) -> Result<()> {
        validate_times(
            self.source_ms.ok_or(DataError("source time unavailable"))?,
            self.received_ms,
            now,
            max_age,
        )
    }
    pub fn instrument(&self) -> &Instrument {
        &self.instrument
    }
    pub fn bids(&self) -> &[Level] {
        &self.bids
    }
    pub fn asks(&self) -> &[Level] {
        &self.asks
    }
    pub fn source_ms(&self) -> Option<i64> {
        self.source_ms
    }
    pub fn received_ms(&self) -> i64 {
        self.received_ms
    }
    pub fn provenance(&self) -> &str {
        &self.provenance
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_decimals_and_times() {
        for v in ["NaN", "Infinity", "-Infinity", "1e999999999"] {
            assert!(decimal(v).is_err());
        }
        assert!(validate_times(100, 101, 110, 10).is_ok());
        for (s, r, n, a) in [
            (0, 1, 1, 1),
            (102, 101, 110, 10),
            (99, 101, 110, 10),
            (100, 111, 110, 10),
            (1, 1, 1, 0),
        ] {
            assert!(validate_times(s, r, n, a).is_err());
        }
    }
    #[test]
    fn rejects_missing_source_and_crossed_books() {
        let i = Instrument::new(
            "okx".into(),
            "BTC/USDT".into(),
            "BTC-USDT".into(),
            MarketKind::Spot,
            "BTC".into(),
            "USDT".into(),
            None,
            None,
        )
        .unwrap();
        let level = |v| Level::new(BigDecimal::from(v), BigDecimal::from(1)).unwrap();
        assert!(
            OrderBook::new(
                i.clone(),
                vec![level(2)],
                vec![level(1)],
                Some(1),
                1,
                "rest".into()
            )
            .is_err()
        );
        let b = OrderBook::new(i, vec![level(1)], vec![level(2)], None, 1, "rest".into()).unwrap();
        assert!(b.validate_at(1, 1).is_err());
    }
}
