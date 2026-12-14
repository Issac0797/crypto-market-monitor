//! Bounded background public feeds; snapshots retain their exchange publication times.
use crate::config::Config;
use crate::models::{Instrument, OrderBook};
use crate::public_api::{Funding, PublicApi, now_ms, stream_kraken_books, stream_okx_funding};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::task::JoinHandle;

#[derive(Clone, Default)]
pub struct Snapshot {
    pub books: BTreeMap<String, OrderBook>,
    pub funding: BTreeMap<String, Funding>,
    pub errors: BTreeMap<String, String>,
}
impl Snapshot {
    fn publish_book(&mut self, key: &str, book: OrderBook) -> bool {
        if let Some(old) = self.books.get(key) {
            if old.source_ms() > book.source_ms()
                || (old.source_ms() == book.source_ms()
                    && (old.instrument() != book.instrument()
                        || old.bids() != book.bids()
                        || old.asks() != book.asks()))
            {
                self.errors
                    .insert(key.into(), "source_version_conflict".into());
                return false;
            }
            if old.source_ms() == book.source_ms() {
                self.errors.remove(key);
                return true;
            }
        }
        self.books.insert(key.into(), book);
        self.errors.remove(key);
        true
    }
    fn publish_funding(&mut self, symbol: &str, f: Funding) -> bool {
        let key = format!("funding:{symbol}");
        if let Some(old) = self.funding.get(symbol) {
            if old.source_ms > f.source_ms
                || (old.source_ms == f.source_ms
                    && (old.rate != f.rate
                        || old.settlement_ms != f.settlement_ms
                        || old.interval_ms != f.interval_ms))
            {
                self.errors.insert(key, "source_version_conflict".into());
                return false;
            }
            if old.source_ms == f.source_ms {
                self.errors.remove(&key);
                return true;
            }
        }
        self.funding.insert(symbol.into(), f);
        self.errors.remove(&key);
        true
    }
}
pub struct Feeds {
    latest: Arc<RwLock<Snapshot>>,
    tasks: Vec<JoinHandle<()>>,
}
impl Feeds {
    pub fn start(config: &Config) -> crate::public_api::Result<Self> {
        let api = PublicApi::new()?;
        let latest = Arc::new(RwLock::new(Snapshot::default()));
        let mut feeds = Self {
            latest,
            tasks: Vec::new(),
        };
        for symbol in &config.symbols {
            feeds.book_task(
                api.clone(),
                "okx",
                symbol,
                config.poll_seconds as u64,
                config.max_age_ms,
            );
            if config.basis.is_some() || config.funding.is_some() {
                let perp = format!("{symbol}:USDT");
                feeds.book_task(
                    api.clone(),
                    "okx",
                    &perp,
                    config.poll_seconds as u64,
                    config.max_age_ms,
                );
                if config.funding.is_some() {
                    feeds.funding_task(api.clone(), perp, config.max_age_ms);
                }
            }
        }
        if config.stablecoin.is_some() || config.usde.as_ref().is_some_and(|u| u.fallback) {
            let interval = config
                .usde
                .as_ref()
                .filter(|u| u.fallback)
                .map(|u| u.quote_poll_seconds)
                .unwrap_or(config.poll_seconds as u64);
            for symbol in ["USDT/USD", "USDC/USD"] {
                feeds.book_task(api.clone(), "bitstamp", symbol, interval, config.max_age_ms);
            }
        }
        if config.reliability.as_ref().is_some_and(|p| p.usdc_fallback) {
            feeds.book_task(api.clone(), "kraken", "USDC/USD", 5, config.max_age_ms);
        }
        if let Some(u) = &config.usde {
            feeds.book_task(
                api.clone(),
                "kraken",
                "USDE/USD",
                u.quote_poll_seconds,
                u.max_age_ms,
            );
            if u.fallback {
                feeds.book_task(
                    api,
                    &u.cross_venue,
                    &u.cross_symbol,
                    u.quote_poll_seconds,
                    u.max_age_ms,
                );
            }
        }
        Ok(feeds)
    }
    fn book_task(
        &mut self,
        api: PublicApi,
        venue: &str,
        symbol: &str,
        interval: u64,
        max_age: i64,
    ) {
        let (venue, symbol) = (venue.to_owned(), symbol.to_owned());
        let latest = self.latest.clone();
        self.tasks.push(tokio::spawn(async move {
            let key = format!("{venue}:{symbol}");
            let mut instrument: Option<Instrument> = None;
            let mut refresh_at = 0;
            loop {
                let result = async {
                    if instrument.is_none() || now_ms() >= refresh_at {
                        let refreshed = match venue.as_str() {
                            "okx" => api.okx_instrument(&symbol).await?,
                            "bitstamp" => api
                                .bitstamp_instruments()
                                .await?
                                .into_iter()
                                .find(|i| i.symbol() == symbol)
                                .ok_or("missing fiat instrument")?,
                            "bybit" => api.bybit_instrument().await?,
                            "kraken" => api.kraken_instrument(&symbol).await?,
                            _ => return Err("unreviewed feed".into()),
                        };
                        if instrument.as_ref().is_some_and(|i| i != &refreshed) {
                            return Err("market identity changed".into());
                        }
                        instrument = Some(refreshed);
                        refresh_at = now_ms() + 21600000;
                    }
                    let i = instrument.as_ref().ok_or("missing instrument")?;
                    if venue == "kraken" {
                        stream_kraken_books(i, max_age, |book| {
                            latest
                                .write()
                                .expect("feed cache poisoned")
                                .publish_book(&key, book)
                        })
                        .await?;
                        return Ok(None);
                    }
                    let book = match venue.as_str() {
                        "okx" => api.okx_book(i).await?,
                        "bitstamp" => api.bitstamp_book(i).await?,
                        "bybit" => api.bybit_book(i).await?,
                        _ => return Err("unreviewed feed".into()),
                    };
                    book.validate_at(now_ms(), max_age)?;
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Some(book))
                }
                .await;
                let success = result.is_ok();
                {
                    let mut cache = latest.write().expect("feed cache poisoned");
                    match result {
                        Ok(Some(book)) => {
                            cache.publish_book(&key, book);
                        }
                        Ok(None) => {}
                        Err(_) => {
                            cache
                                .errors
                                .insert(key.clone(), "public_feed_unavailable_or_invalid".into());
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(if success { interval } else { 5 })).await;
            }
        }));
    }
    fn funding_task(&mut self, api: PublicApi, symbol: String, max_age: i64) {
        let latest = self.latest.clone();
        self.tasks.push(tokio::spawn(async move {
            loop {
                let result = async {
                    let i = api.okx_instrument(&symbol).await?;
                    stream_okx_funding(&i, max_age, |f| {
                        latest
                            .write()
                            .expect("feed cache poisoned")
                            .publish_funding(&symbol, f)
                    })
                    .await
                }
                .await;
                if result.is_err() {
                    latest
                        .write()
                        .expect("feed cache poisoned")
                        .errors
                        .insert(format!("funding:{symbol}"), "funding_unavailable".into());
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }));
    }
    pub async fn snapshot(&self) -> Snapshot {
        self.latest.read().expect("feed cache poisoned").clone()
    }
    pub fn healthy_tasks(&self) -> bool {
        self.tasks.iter().all(|t| !t.is_finished())
    }
    pub async fn close(mut self) {
        for t in &self.tasks {
            t.abort();
        }
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
    }
}
impl Drop for Feeds {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Level, MarketKind};
    fn book(stamp: i64, received: i64, bid: i64) -> OrderBook {
        let i = Instrument::new(
            "kraken".into(),
            "USDC/USD".into(),
            "USDCUSD".into(),
            MarketKind::Spot,
            "USDC".into(),
            "USD".into(),
            None,
            None,
        )
        .unwrap();
        OrderBook::new(
            i,
            vec![Level::new(bid.into(), 1.into()).unwrap()],
            vec![Level::new(3.into(), 1.into()).unwrap()],
            Some(stamp),
            received,
            "ws".into(),
        )
        .unwrap()
    }
    #[test]
    fn book_versions_reject_conflict_and_preserve_receipt() {
        let mut s = Snapshot::default();
        assert!(s.publish_book("k", book(100, 101, 1)));
        assert!(s.publish_book("k", book(100, 102, 1)));
        assert_eq!(s.books["k"].received_ms(), 101);
        assert!(!s.publish_book("k", book(100, 103, 2)));
        assert!(!s.publish_book("k", book(99, 103, 1)));
        assert!(s.errors.contains_key("k"));
        assert_eq!(
            s.books["k"].bids()[0].price(),
            &bigdecimal::BigDecimal::from(1)
        );
        assert!(s.publish_book("k", book(104, 105, 2)));
        assert!(!s.errors.contains_key("k"));
    }
    #[test]
    fn funding_versions_include_settlement_and_interval() {
        let mut s = Snapshot::default();
        let f = Funding {
            rate: 1.into(),
            source_ms: 100,
            received_ms: 101,
            settlement_ms: 200,
            interval_ms: 100,
        };
        assert!(s.publish_funding("p", f.clone()));
        let mut copy = f.clone();
        copy.received_ms = 102;
        assert!(s.publish_funding("p", copy));
        assert_eq!(s.funding["p"].received_ms, 101);
        for changed in 0..4 {
            let mut copy = f.clone();
            match changed {
                0 => copy.source_ms = 99,
                1 => copy.rate = 2.into(),
                2 => copy.settlement_ms = 201,
                _ => copy.interval_ms = 101,
            }
            assert!(!s.publish_funding("p", copy));
            assert!(s.errors.contains_key("funding:p"));
        }
        let mut next = f;
        next.source_ms = 102;
        next.received_ms = 103;
        assert!(s.publish_funding("p", next));
        assert!(!s.errors.contains_key("funding:p"));
    }
}
