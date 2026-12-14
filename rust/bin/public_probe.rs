//! Bounded native public diagnostics. Never reads credentials or opens a state DB.
use crypto_market_monitor::config::Config;
use crypto_market_monitor::metrics;
use crypto_market_monitor::models::{OrderBook, decimal};
use crypto_market_monitor::public_api::{
    PublicApi, Result, kraken_book, now_ms, okx_funding_fresh,
};
use futures_util::future::join_all;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::Instant;

async fn run(config: &Config) -> Result<Value> {
    let start = Instant::now();
    let api = PublicApi::new()?;
    let mut requested = config.symbols.clone();
    if config.basis.is_some() || config.funding.is_some() {
        requested.extend(config.symbols.iter().map(|s| format!("{s}:USDT")));
    }
    let prepared = join_all(requested.iter().map(|symbol| async {
        let i = api.okx_instrument(symbol).await?;
        let funding = if config.funding.is_some() && symbol.ends_with(":USDT") {
            let fresh = okx_funding_fresh(&i, config.max_age_ms).await;
            Some(match fresh {
                Ok(f) => Ok(f),
                Err(_) => api.okx_funding(&i).await,
            })
        } else {
            None
        };
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((i, funding))
    }))
    .await;
    let okx_job = async {
        join_all(prepared.into_iter().map(|result| {
            let api = &api;
            async move {
                let (i, funding) = result?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                    api.okx_book(&i).await?,
                    funding,
                ))
            }
        }))
        .await
    };
    let fiat_job = async {
        if config.stablecoin.is_none() && !config.usde.as_ref().is_some_and(|u| u.fallback) {
            return Ok(Vec::new());
        }
        let instruments = api.bitstamp_instruments().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
            join_all(
                instruments
                    .iter()
                    .map(|i| async { (i.symbol().to_owned(), api.bitstamp_book(i).await) }),
            )
            .await,
        )
    };
    let direct_job = async {
        if config.usde.is_none() {
            return Ok(None);
        }
        let i = api.kraken_instrument("USDE/USD").await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Some(
            kraken_book(&i, config.max_age_ms).await?,
        ))
    };
    let cross_job = async {
        let Some(u) = &config.usde else {
            return Ok(None);
        };
        if !u.fallback {
            return Ok(None);
        }
        let book = if u.cross_venue == "bybit" {
            let i = api.bybit_instrument().await?;
            api.bybit_book(&i).await?
        } else {
            let i = api.kraken_instrument("USDE/USDT").await?;
            kraken_book(&i, u.max_age_ms).await?
        };
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Some(book))
    };
    let fallback_job = async {
        if !config.reliability.as_ref().is_some_and(|p| p.usdc_fallback) {
            return Ok(None);
        }
        let i = api.kraken_instrument("USDC/USD").await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Some(
            kraken_book(&i, config.max_age_ms).await?,
        ))
    };
    let (okx_results, fiat_results, direct, cross, fallback) =
        tokio::join!(okx_job, fiat_job, direct_job, cross_job, fallback_job);
    let now = now_ms();
    let mut books: Vec<OrderBook> = Vec::new();
    let mut feeds = Map::new();
    for (symbol, result) in requested.iter().zip(okx_results) {
        match result {
            Ok((book, funding)) => {
                feeds.insert(
                    format!("okx:book:{symbol}"),
                    book_health(&book, now, config.max_age_ms),
                );
                if let Some(result) = funding {
                    let value = result.and_then(|f| {
                        let rate = metrics::funding(
                            &f.rate,
                            f.source_ms,
                            f.received_ms,
                            f.settlement_ms,
                            f.interval_ms,
                            now,
                            config.max_age_ms,
                        )?;
                        Ok(json!({"status":"fresh","source_ms":f.source_ms,
                            "received_ms":f.received_ms,"rate_8h":rate.to_string()}))
                    });
                    feeds.insert(
                        format!("okx:funding:{symbol}"),
                        value.unwrap_or_else(|_| unavailable()),
                    );
                }
                books.push(book);
            }
            Err(_) => {
                feeds.insert(format!("okx:book:{symbol}"), unavailable());
                if config.funding.is_some() && symbol.ends_with(":USDT") {
                    feeds.insert(format!("okx:funding:{symbol}"), unavailable());
                }
            }
        }
    }
    let fiat = fiat_results.unwrap_or_else(|_| {
        ["USDT/USD", "USDC/USD"]
            .into_iter()
            .map(|symbol| (symbol.to_owned(), Err("fiat metadata unavailable".into())))
            .collect()
    });
    for (symbol, result) in fiat {
        match result {
            Ok(book) => {
                feeds.insert(
                    format!("bitstamp:book:{symbol}"),
                    book_health(&book, now, config.max_age_ms),
                );
                books.push(book);
            }
            Err(_) => {
                feeds.insert(format!("bitstamp:book:{symbol}"), unavailable());
            }
        }
    }
    if let Some(rule) = &config.basis {
        for symbol in &config.symbols {
            let result = (|| -> Result<Value> {
                let spot = find(&books, "okx", symbol)?;
                let perp = find(&books, "okx", &format!("{symbol}:USDT"))?;
                let value = metrics::basis(
                    spot,
                    perp,
                    now,
                    config.max_age_ms,
                    rule.max_skew_ms.unwrap_or(10000),
                    &decimal(rule.min_depth_usdt.as_deref().unwrap_or("1000"))?,
                )?;
                Ok(json!({"status":"fresh","value":value.to_string()}))
            })();
            feeds.insert(
                format!("basis:{symbol}"),
                result.unwrap_or_else(|_| unavailable()),
            );
        }
    }
    if let Some(rule) = &config.stablecoin {
        for symbol in ["USDT/USD", "USDC/USD"] {
            let check = |book: &OrderBook| -> Result<Value> {
                let value = metrics::stablecoin(
                    book,
                    now,
                    config.max_age_ms,
                    &decimal(rule.min_depth_usd.as_deref().unwrap_or("1000"))?,
                    &decimal(&rule.recovery)?,
                    config.reliability.as_ref().is_some_and(|p| p.usdc_fallback),
                )?;
                Ok(
                    json!({"status":"fresh","value":value.to_string(),"source":book.instrument().venue(),
                    "source_ms":book.source_ms()}),
                )
            };
            let mut result = find(&books, "bitstamp", symbol).and_then(check);
            if result.is_err()
                && symbol == "USDC/USD"
                && let Ok(Some(book)) = &fallback
            {
                result = check(book);
            }
            feeds.insert(
                format!("stablecoin:{symbol}"),
                result.unwrap_or_else(|_| unavailable()),
            );
        }
    }
    if let Some(u) = &config.usde {
        let bounds = metrics::UsdeBounds {
            max_age_ms: u.max_age_ms,
            max_skew_ms: u.max_skew_ms,
            max_spread: decimal(&u.max_spread)?,
            minimum_depth_usd: decimal(&u.min_depth_usd)?,
            reference_usd: decimal(&u.reference_usd)?,
        };
        let result = (|| -> Result<metrics::UsdeQuote> {
            if let Ok(Some(book)) = &direct
                && let Ok(quote) = metrics::usde_direct(book, now, &bounds)
            {
                return Ok(quote);
            }
            if let Ok(Some(book)) = &cross
                && u.fallback
            {
                return Ok(metrics::usde_cross(
                    book,
                    find(&books, "bitstamp", "USDT/USD")?,
                    &u.cross_venue,
                    now,
                    &bounds,
                )?);
            }
            Err("USDe feeds unavailable".into())
        })();
        feeds.insert(
            "usde:USDE/USD".into(),
            result
                .map(|q| {
                    json!({"status":"fresh","route":q.context,
            "source_ms":q.source_ms,"value":q.value.to_string()})
                })
                .unwrap_or_else(|_| unavailable()),
        );
    }
    let mut source_feeds = Map::new();
    for (key, result, age) in [
        (
            "kraken:book:USDE/USD".to_owned(),
            &direct,
            config
                .usde
                .as_ref()
                .map_or(config.max_age_ms, |u| u.max_age_ms),
        ),
        (
            config.usde.as_ref().map_or_else(
                || "cross:disabled".into(),
                |u| format!("{}:book:{}", u.cross_venue, u.cross_symbol),
            ),
            &cross,
            config
                .usde
                .as_ref()
                .map_or(config.max_age_ms, |u| u.max_age_ms),
        ),
        (
            "kraken:book:USDC/USD".to_owned(),
            &fallback,
            config.max_age_ms,
        ),
    ] {
        source_feeds.insert(
            key,
            match result {
                Ok(Some(book)) => book_health(book, now, age),
                Ok(None) => json!({"status":"disabled"}),
                Err(_) => unavailable(),
            },
        );
    }
    let healthy = feeds.values().all(|v| v["status"] == "fresh");
    Ok(
        json!({"runtime":"rust-public-probe","updated_ms":now,"config_sha256":config.fingerprint,
        "status":if healthy { "fresh" } else { "sampling_partial" },"elapsed_ms":start.elapsed().as_millis(),
        "feeds":feeds,"source_feeds":source_feeds,"telegram":false,"risk_window_status":"not_evaluated","production_status":"not_inspected"}),
    )
}
fn unavailable() -> Value {
    json!({"status":"unavailable_or_invalid"})
}
fn book_health(book: &OrderBook, now: i64, max_age: i64) -> Value {
    if book.validate_at(now, max_age).is_err() {
        return unavailable();
    }
    json!({"status":"fresh","source_ms":book.source_ms(),"received_ms":book.received_ms(),
        "mid":metrics::midpoint(book).map(|v|v.to_string()).ok()})
}
fn find<'a>(books: &'a [OrderBook], venue: &str, symbol: &str) -> Result<&'a OrderBook> {
    books
        .iter()
        .find(|b| b.instrument().venue() == venue && b.instrument().symbol() == symbol)
        .ok_or_else(|| "missing book".into())
}
fn args() -> Result<PathBuf> {
    let mut arguments = std::env::args().skip(1);
    let mut config = None;
    let mut once = false;
    while let Some(arg) = arguments.next() {
        match arg.as_str() {
            "--once" => once = true,
            "--config" => config = arguments.next().map(PathBuf::from),
            _ => return Err("usage: cmm-public-probe --once --config <path>".into()),
        }
    }
    if !once {
        return Err("explicit --once required".into());
    }
    config.ok_or_else(|| "explicit --config required".into())
}
#[tokio::main]
async fn main() {
    let result = async {
        let path = args()?;
        let config = Config::load(&path).map_err(|_| "invalid public configuration")?;
        run(&config).await
    }
    .await;
    match result {
        Ok(report) => {
            println!("{report}");
            if report["status"] != "fresh" {
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
