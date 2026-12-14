//! Validated price, basis, funding, and fiat peg observations.
use crate::decimal_math::{add, div, mul, sub};
use crate::models::{DataError, MarketKind, OrderBook, Result, validate_times};
use bigdecimal::BigDecimal;

pub fn midpoint(book: &OrderBook) -> Result<BigDecimal> {
    div(
        &add(book.bids()[0].price(), book.asks()[0].price()),
        &BigDecimal::from(2),
    )
}
pub fn change(current: &BigDecimal, baseline: &BigDecimal) -> Result<BigDecimal> {
    if current <= &BigDecimal::from(0) || baseline <= &BigDecimal::from(0) {
        return Err(DataError("positive prices required"));
    }
    Ok(sub(&div(current, baseline)?, &BigDecimal::from(1)))
}
pub(crate) fn depth(
    book: &OrderBook,
    conversion: &BigDecimal,
    minimum: &BigDecimal,
) -> Result<BigDecimal> {
    let one = BigDecimal::from(1);
    let multiplier = book.instrument().contract_size().unwrap_or(&one);
    let mut depths = Vec::with_capacity(2);
    for side in [book.bids(), book.asks()] {
        let sum = side.iter().fold(BigDecimal::from(0), |total, level| {
            add(
                &total,
                &mul(
                    &mul(&mul(level.price(), level.quantity()), multiplier),
                    conversion,
                ),
            )
        });
        if sum < *minimum {
            return Err(DataError("insufficient two sided depth"));
        }
        depths.push(sum);
    }
    Ok(depths.into_iter().min().unwrap())
}

pub fn basis(
    spot: &OrderBook,
    perp: &OrderBook,
    now: i64,
    max_age: i64,
    max_skew: i64,
    minimum_depth: &BigDecimal,
) -> Result<BigDecimal> {
    spot.validate_at(now, max_age)?;
    perp.validate_at(now, max_age)?;
    let (left, right) = (spot.instrument(), perp.instrument());
    if left.venue() != "okx"
        || right.venue() != left.venue()
        || left.kind() != MarketKind::Spot
        || right.kind() != MarketKind::Perpetual
        || !["BTC/USDT", "ETH/USDT"].contains(&left.symbol())
        || right.symbol() != format!("{}:USDT", left.symbol())
        || right.base() != left.base()
        || left.quote() != "USDT"
        || right.quote() != left.quote()
        || right.settlement() != Some("USDT")
    {
        return Err(DataError("basis identity mismatch"));
    }
    if max_skew <= 0 || (spot.source_ms().unwrap() - perp.source_ms().unwrap()).abs() > max_skew {
        return Err(DataError("basis source skew"));
    }
    for book in [spot, perp] {
        depth(book, &BigDecimal::from(1), minimum_depth)?;
    }
    change(&midpoint(perp)?, &midpoint(spot)?)
}

#[allow(clippy::too_many_arguments)]
pub fn funding(
    rate: &BigDecimal,
    source_ms: i64,
    received_ms: i64,
    settlement_ms: i64,
    interval_ms: i64,
    now: i64,
    max_age: i64,
) -> Result<BigDecimal> {
    validate_times(source_ms, received_ms, now, max_age)?;
    if rate.abs() > 1 || settlement_ms <= now || interval_ms <= 0 {
        return Err(DataError("invalid funding rate or settlement cycle"));
    }
    div(
        &mul(rate, &BigDecimal::from(28800000)),
        &BigDecimal::from(interval_ms),
    )
}

pub fn stablecoin(
    book: &OrderBook,
    now: i64,
    max_age: i64,
    minimum_depth: &BigDecimal,
    recovery: &BigDecimal,
    usdc_fallback: bool,
) -> Result<BigDecimal> {
    book.validate_at(now, max_age)?;
    let i = book.instrument();
    if i.kind() != MarketKind::Spot
        || i.quote() != "USD"
        || !["USDT/USD", "USDC/USD"].contains(&i.symbol())
        || format!("{}/USD", i.base()) != i.symbol()
        || match i.venue() {
            "bitstamp" => i.native_id() != i.symbol().replace('/', "").to_lowercase(),
            "kraken" => !usdc_fallback || i.symbol() != "USDC/USD" || i.native_id() != "USDCUSD",
            _ => true,
        }
    {
        return Err(DataError("unreviewed fiat USD identity"));
    }
    let (bid, ask, one) = (
        book.bids()[0].price(),
        book.asks()[0].price(),
        BigDecimal::from(1),
    );
    let value = if bid > &one {
        sub(bid, &one)
    } else if ask < &one {
        sub(ask, &one)
    } else {
        BigDecimal::from(0)
    };
    if value.abs() <= *recovery && sub(bid, &one).abs().max(sub(ask, &one).abs()) > *recovery {
        return Err(DataError("stablecoin spread cannot confirm recovery"));
    }
    depth(book, &one, minimum_depth)?;
    Ok(value)
}

#[derive(Debug, Clone)]
pub struct UsdeBounds {
    pub max_age_ms: i64,
    pub max_skew_ms: i64,
    pub max_spread: BigDecimal,
    pub minimum_depth_usd: BigDecimal,
    pub reference_usd: BigDecimal,
}
#[derive(Debug, Clone)]
pub struct UsdeQuote {
    pub bid: BigDecimal,
    pub ask: BigDecimal,
    pub source_ms: i64,
    pub context: String,
    pub value: BigDecimal,
}
fn check_usde(
    book: &OrderBook,
    venue: &str,
    symbol: &str,
    now: i64,
    bounds: &UsdeBounds,
) -> Result<()> {
    book.validate_at(now, bounds.max_age_ms)?;
    let i = book.instrument();
    if i.venue() != venue
        || i.symbol() != symbol
        || i.kind() != MarketKind::Spot
        || format!("{}/{}", i.base(), i.quote()) != symbol
    {
        return Err(DataError("USDe quote identity mismatch"));
    }
    if div(
        &sub(book.asks()[0].price(), book.bids()[0].price()),
        &midpoint(book)?,
    )? > bounds.max_spread
    {
        return Err(DataError("USDe spread too wide"));
    }
    Ok(())
}
pub fn usde_direct(book: &OrderBook, now: i64, bounds: &UsdeBounds) -> Result<UsdeQuote> {
    check_usde(book, "kraken", "USDE/USD", now, bounds)?;
    depth(book, &BigDecimal::from(1), &bounds.minimum_depth_usd)?;
    Ok(UsdeQuote {
        bid: book.bids()[0].price().clone(),
        ask: book.asks()[0].price().clone(),
        source_ms: book.source_ms().unwrap(),
        context: book.instrument().key(),
        value: change(&midpoint(book)?, &bounds.reference_usd)?,
    })
}
pub fn usde_cross(
    cross: &OrderBook,
    conversion: &OrderBook,
    venue: &str,
    now: i64,
    bounds: &UsdeBounds,
) -> Result<UsdeQuote> {
    if !["bybit", "kraken"].contains(&venue) {
        return Err(DataError("unreviewed USDe cross venue"));
    }
    check_usde(cross, venue, "USDE/USDT", now, bounds)?;
    check_usde(conversion, "bitstamp", "USDT/USD", now, bounds)?;
    if (cross.source_ms().unwrap() - conversion.source_ms().unwrap()).abs() > bounds.max_skew_ms {
        return Err(DataError("USDe cross source skew"));
    }
    depth(
        cross,
        conversion.bids()[0].price(),
        &bounds.minimum_depth_usd,
    )?;
    depth(conversion, &BigDecimal::from(1), &bounds.minimum_depth_usd)?;
    let bid = mul(cross.bids()[0].price(), conversion.bids()[0].price());
    let ask = mul(cross.asks()[0].price(), conversion.asks()[0].price());
    let mid = div(&add(&bid, &ask), &BigDecimal::from(2))?;
    if div(&sub(&ask, &bid), &mid)? > bounds.max_spread {
        return Err(DataError("USDe composite spread"));
    }
    Ok(UsdeQuote {
        value: change(&mid, &bounds.reference_usd)?,
        bid,
        ask,
        source_ms: cross
            .source_ms()
            .unwrap()
            .max(conversion.source_ms().unwrap()),
        context: format!(
            "{}*{}",
            cross.instrument().key(),
            conversion.instrument().key()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Instrument, Level, decimal};
    fn book(venue: &str, symbol: &str, id: &str, bid: &str, ask: &str, stamp: i64) -> OrderBook {
        let (base, quote) = symbol.split_once('/').unwrap();
        let i = Instrument::new(
            venue.into(),
            symbol.into(),
            id.into(),
            MarketKind::Spot,
            base.into(),
            quote.into(),
            None,
            None,
        )
        .unwrap();
        let level = |p| Level::new(decimal(p).unwrap(), decimal("10000").unwrap()).unwrap();
        OrderBook::new(
            i,
            vec![level(bid)],
            vec![level(ask)],
            Some(stamp),
            stamp,
            "test".into(),
        )
        .unwrap()
    }
    #[test]
    fn stablecoin_requires_both_quotes_for_recovery_and_fiat_identity() {
        let check = |b: &OrderBook| {
            stablecoin(
                b,
                100000,
                30000,
                &decimal("1000").unwrap(),
                &decimal("0.0025").unwrap(),
                false,
            )
        };
        assert_eq!(
            check(&book(
                "bitstamp", "USDT/USD", "usdtusd", "0.994", "0.995", 100000
            ))
            .unwrap(),
            decimal("-0.005").unwrap()
        );
        assert!(
            check(&book(
                "bitstamp", "USDT/USD", "usdtusd", "0.99", "1.001", 100000
            ))
            .is_err()
        );
        assert!(
            check(&book(
                "bitstamp", "USDT/USD", "usdtusd", "1.002", "1.003", 100000
            ))
            .is_err()
        );
        assert!(
            check(&book(
                "bybit", "USDT/USD", "usdtusd", "0.999", "1.001", 100000
            ))
            .is_err()
        );
        assert!(
            check(&book(
                "bitstamp", "USDT/USD", "usdtusd", "0.999", "1.001", 60000
            ))
            .is_err()
        );
    }
    #[test]
    fn cross_rejects_stale_skewed_legs_and_preserves_latest_source_time() {
        let bounds = UsdeBounds {
            max_age_ms: 30000,
            max_skew_ms: 10000,
            max_spread: decimal("0.002").unwrap(),
            minimum_depth_usd: decimal("1000").unwrap(),
            reference_usd: decimal("1").unwrap(),
        };
        let cross = book("bybit", "USDE/USDT", "USDEUSDT", "0.9998", "1.0000", 100000);
        let convert = book(
            "bitstamp", "USDT/USD", "usdtusd", "0.9999", "1.0001", 105000,
        );
        let quote = usde_cross(&cross, &convert, "bybit", 110000, &bounds).unwrap();
        assert_eq!(quote.source_ms, 105000);
        assert!(usde_cross(&cross, &convert, "bybit", 140000, &bounds).is_err());
        let convert = book(
            "bitstamp", "USDT/USD", "usdtusd", "0.9999", "1.0001", 115000,
        );
        assert!(usde_cross(&cross, &convert, "bybit", 115000, &bounds).is_err());
    }
    #[test]
    fn funding_uses_source_cycle_and_rejects_expired_settlement() {
        let rate = decimal("0.001").unwrap();
        assert_eq!(
            funding(&rate, 100000, 100010, 200000, 14400000, 100020, 30000).unwrap(),
            decimal("0.002").unwrap()
        );
        assert!(funding(&rate, 100000, 100010, 100020, 14400000, 100020, 30000).is_err());
        assert!(funding(&rate, 100000, 100010, 200000, 0, 100020, 30000).is_err());
    }
}
