//! Strict TOML loading. Fingerprints hash original bytes, including line endings.
use crate::models::decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveRule {
    pub window_ms: i64,
    pub threshold: String,
    pub recovery: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricRule {
    pub threshold: String,
    pub recovery: String,
    pub confirm_ms: i64,
    pub max_gap_ms: Option<i64>,
    pub max_skew_ms: Option<i64>,
    pub min_depth_usdt: Option<String>,
    pub min_depth_usd: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Reliability {
    pub max_attempts: i64,
    pub merge_ms: i64,
    pub max_batch: i64,
    pub cooldown_ms: i64,
    pub history_limit: i64,
    pub commands: bool,
    pub usdc_fallback: bool,
    pub data_recovery_ms: i64,
}
impl Default for Reliability {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            merge_ms: 3000,
            max_batch: 3,
            cooldown_ms: 2700000,
            history_limit: 5000,
            commands: true,
            usdc_fallback: false,
            data_recovery_ms: 0,
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Usde {
    pub reference_usd: String,
    pub threshold: String,
    pub recovery: String,
    pub confirm_ms: i64,
    pub max_gap_ms: i64,
    pub max_age_ms: i64,
    pub max_skew_ms: i64,
    pub max_spread: String,
    pub min_depth_usd: String,
    pub direct_venue: String,
    pub direct_symbol: String,
    pub cross_venue: String,
    pub cross_symbol: String,
    pub conversion_venue: String,
    pub conversion_symbol: String,
    pub fallback: bool,
    pub watch_timeout_seconds: u64,
    pub retry_seconds: u64,
    pub refresh_seconds: u64,
    pub quote_poll_seconds: u64,
}
impl Default for Usde {
    fn default() -> Self {
        Self {
            reference_usd: "1".into(),
            threshold: "0.005".into(),
            recovery: "0.0025".into(),
            confirm_ms: 60000,
            max_gap_ms: 45000,
            max_age_ms: 30000,
            max_skew_ms: 10000,
            max_spread: "0.002".into(),
            min_depth_usd: "1000".into(),
            direct_venue: "kraken".into(),
            direct_symbol: "USDE/USD".into(),
            cross_venue: "kraken".into(),
            cross_symbol: "USDE/USDT".into(),
            conversion_venue: "bitstamp".into(),
            conversion_symbol: "USDT/USD".into(),
            fallback: true,
            watch_timeout_seconds: 60,
            retry_seconds: 5,
            refresh_seconds: 21600,
            quote_poll_seconds: 5,
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub mode: String,
    pub symbols: Vec<String>,
    pub poll_seconds: i64,
    pub max_age_ms: i64,
    pub max_gap_ms: i64,
    pub confirm_ms: i64,
    pub cooldown_ms: i64,
    pub rules: Vec<MoveRule>,
    pub basis: Option<MetricRule>,
    pub funding: Option<MetricRule>,
    pub stablecoin: Option<MetricRule>,
    pub usde: Option<Usde>,
    pub reliability: Option<Reliability>,
    #[serde(skip)]
    pub fingerprint: String,
}
fn bounds(value: i64, low: i64, high: i64) -> Result<()> {
    if !(low..=high).contains(&value) {
        return Err("configuration bound invalid".into());
    }
    Ok(())
}
fn hysteresis(threshold: &str, recovery: &str) -> Result<()> {
    let (t, r) = (decimal(threshold)?, decimal(recovery)?);
    if r <= 0 || r >= t || t > decimal("0.5")? {
        return Err("invalid configuration hysteresis".into());
    }
    Ok(())
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        Self::parse(&std::fs::read(path)?)
    }
    pub fn parse(content: &[u8]) -> Result<Self> {
        let mut c: Self = toml::from_str(std::str::from_utf8(content)?)?;
        if c.mode != "market-risk"
            || c.symbols.is_empty()
            || c.symbols.len() > 2
            || c.symbols
                .iter()
                .any(|s| !["BTC/USDT", "ETH/USDT"].contains(&s.as_str()))
            || c.symbols.len() == 2 && c.symbols[0] == c.symbols[1]
        {
            return Err("unreviewed monitor identity".into());
        }
        for (v, l, h) in [
            (c.poll_seconds, 5, 30),
            (c.max_age_ms, 1, 30000),
            (c.max_gap_ms, 1000, 60000),
            (c.confirm_ms, 15000, 120000),
            (c.cooldown_ms, 60000, 3600000),
        ] {
            bounds(v, l, h)?;
        }
        if c.max_gap_ms < c.poll_seconds * 2000 || c.rules.is_empty() || c.rules.len() > 2 {
            return Err("invalid sampling or rule count".into());
        }
        for rule in &c.rules {
            if ![300000, 900000].contains(&rule.window_ms) {
                return Err("unreviewed window".into());
            }
            hysteresis(&rule.threshold, &rule.recovery)?;
        }
        if c.rules.len() == 2 && c.rules[0].window_ms == c.rules[1].window_ms {
            return Err("duplicate window".into());
        }
        for (kind, rule) in [
            ("basis", &c.basis),
            ("funding", &c.funding),
            ("stablecoin", &c.stablecoin),
        ] {
            let Some(r) = rule else { continue };
            let valid_fields = match kind {
                "basis" => {
                    r.max_skew_ms.is_some()
                        && r.min_depth_usdt.is_some()
                        && r.min_depth_usd.is_none()
                        && r.max_gap_ms.is_none()
                }
                "funding" => {
                    r.max_gap_ms.is_some()
                        && r.max_skew_ms.is_none()
                        && r.min_depth_usdt.is_none()
                        && r.min_depth_usd.is_none()
                }
                _ => {
                    r.min_depth_usd.is_some()
                        && r.max_skew_ms.is_none()
                        && r.max_gap_ms.is_none()
                        && r.min_depth_usdt.is_none()
                }
            };
            if !valid_fields {
                return Err("invalid metric fields".into());
            }
            hysteresis(&r.threshold, &r.recovery)?;
            bounds(r.confirm_ms, 30000, 180000)?;
            bounds(r.max_gap_ms.unwrap_or(c.max_gap_ms), c.max_gap_ms, 300000)?;
            bounds(r.max_skew_ms.unwrap_or(10000), 1, 10000)?;
            let depth = decimal(
                r.min_depth_usd
                    .as_deref()
                    .or(r.min_depth_usdt.as_deref())
                    .unwrap_or("1000"),
            )?;
            if !(decimal("1000")?..=decimal("1000000")?).contains(&depth) {
                return Err("invalid depth".into());
            }
        }
        if let Some(p) = &c.reliability {
            for (v, l, h) in [
                (p.max_attempts, 1, 10),
                (p.merge_ms, 0, 10000),
                (p.max_batch, 1, 5),
                (p.cooldown_ms, 1800000, 3600000),
                (p.history_limit, 100, 10000),
                (p.data_recovery_ms, 0, 180000),
            ] {
                bounds(v, l, h)?;
            }
        }
        if let Some(u) = &c.usde {
            hysteresis(&u.threshold, &u.recovery)?;
            if decimal(&u.reference_usd)? <= 0
                || decimal(&u.max_spread)? <= 0
                || decimal(&u.max_spread)? > decimal("0.05")?
                || decimal(&u.min_depth_usd)? < 1
            {
                return Err("invalid USDe liquidity bounds".into());
            }
            for (v, l, h) in [
                (u.confirm_ms, 15000, 300000),
                (u.max_gap_ms, 15000, 300000),
                (u.max_age_ms, 1, 30000),
                (u.max_skew_ms, 1, 30000),
            ] {
                bounds(v, l, h)?;
            }
            for (v, l, h) in [
                (u.watch_timeout_seconds, 5, 180),
                (u.retry_seconds, 1, 60),
                (u.refresh_seconds, 60, 86400),
                (u.quote_poll_seconds, 1, 10),
            ] {
                if !(l..=h).contains(&v) {
                    return Err("invalid USDe timing".into());
                }
            }
            if u.direct_venue != "kraken"
                || u.direct_symbol != "USDE/USD"
                || !["kraken", "bybit"].contains(&u.cross_venue.as_str())
                || u.cross_symbol != "USDE/USDT"
                || u.conversion_venue != "bitstamp"
                || u.conversion_symbol != "USDT/USD"
            {
                return Err("unreviewed USDe route".into());
            }
        }
        c.fingerprint = format!("{:x}", Sha256::digest(content));
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frozen_configuration_and_strict_fields() {
        let bytes = include_bytes!("../config/bot-phase4.toml");
        let c = Config::parse(bytes).unwrap();
        assert_eq!(
            c.fingerprint,
            "ba3936b06aea11a66a6b33029fa6394ac833163ba782b552a895607b677b9298"
        );
        let source = std::str::from_utf8(bytes).unwrap();
        assert!(
            Config::parse(
                source
                    .replace("poll_seconds = 15", "poll_seconds = 1")
                    .as_bytes()
            )
            .is_err()
        );
        assert!(
            Config::parse(
                source
                    .replace("threshold = \"0.01\"", "threshold = 0.01")
                    .as_bytes()
            )
            .is_err()
        );
        assert!(Config::parse(format!("unknown = true\n{source}").as_bytes()).is_err());
    }
}
