//! Transactional native price and metric producers. State and outbox commit together.
use crate::config::{Config, MetricRule};
use crate::decimal_math::PythonDecimal;
use crate::decimal_math::mul;
use crate::lifecycle::{MoveState, Phase, Rule, Status, transition};
use crate::metrics::{change, midpoint};
use crate::models::{MarketKind, OrderBook, decimal};
use crate::store::{Store, StoreResult, phase_name, read, write};
use bigdecimal::BigDecimal;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use std::path::Path;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notification_outbox(
event_id TEXT PRIMARY KEY,body TEXT NOT NULL,priority INTEGER NOT NULL,
state TEXT NOT NULL DEFAULT 'pending',attempts INTEGER NOT NULL DEFAULT 0,
next_ms INTEGER NOT NULL DEFAULT 0,sent_ms INTEGER,last_error TEXT);
CREATE INDEX IF NOT EXISTS notification_due ON notification_outbox(state,next_ms,priority);
CREATE TABLE IF NOT EXISTS risk_samples(symbol TEXT,ms INTEGER,price TEXT,PRIMARY KEY(symbol,ms));
CREATE TABLE IF NOT EXISTS risk_state(symbol TEXT,window INTEGER,active INTEGER,candidate INTEGER,
since_ms INTEGER,last_alert_ms INTEGER,PRIMARY KEY(symbol,window));
CREATE TABLE IF NOT EXISTS risk_health(symbol TEXT PRIMARY KEY,failures INTEGER,alerted INTEGER);
CREATE TABLE IF NOT EXISTS bot_b_feed_recovery(symbol TEXT PRIMARY KEY,since_ms INTEGER,last_ms INTEGER);
CREATE TABLE IF NOT EXISTS bot_b_price_warmup(symbol TEXT PRIMARY KEY,since_ms INTEGER);
CREATE TABLE IF NOT EXISTS bot_b_episodes(key TEXT PRIMARY KEY,started_ms INTEGER,peak TEXT,active INTEGER);
CREATE TABLE IF NOT EXISTS bot_b_feed_details(symbol TEXT PRIMARY KEY,last_valid_ms INTEGER,failed_since_ms INTEGER);
CREATE TABLE IF NOT EXISTS derivative_state(kind TEXT,symbol TEXT,last_ms INTEGER,value TEXT,context TEXT,
active INTEGER,candidate INTEGER,since_ms INTEGER,last_alert_ms INTEGER,PRIMARY KEY(kind,symbol));
CREATE TABLE IF NOT EXISTS derivative_source_versions(kind TEXT,symbol TEXT,source TEXT,ms INTEGER,digest TEXT,
PRIMARY KEY(kind,symbol,source));
";

pub struct Engine {
    pub(crate) store: Store,
    pub config: Config,
}
pub struct Observation<'a> {
    pub kind: &'a str,
    pub symbol: &'a str,
    pub value: &'a BigDecimal,
    pub stamp: i64,
    pub context: &'a str,
    pub source: &'a str,
    pub evidence: Value,
    pub versions: &'a [(String, i64, String)],
}
impl Engine {
    pub fn open(path: &Path, config: Config) -> StoreResult<Self> {
        let store = Store::open(path, &config.fingerprint)?;
        store.connection.execute_batch(SCHEMA)?;
        store
            .connection
            .execute_batch("PRAGMA max_page_count=8192;")?;
        Ok(Self { store, config })
    }
    pub fn connection(&mut self) -> &mut Connection {
        &mut self.store.connection
    }
    pub fn suppress_pending_diagnostics(&mut self) -> StoreResult<()> {
        self.store.connection.execute_batch(
            "UPDATE notification_outbox SET state='suppressed' WHERE state='pending'
             AND event_id LIKE 'engine:bot-b:%'
             AND json_extract(body,'$.status') IN
             ('DATA_UNAVAILABLE','DATA_RECOVERED','DATA_GAP_REWARMING');",
        )?;
        Ok(())
    }
    pub fn derivative_summary(&self) -> StoreResult<Value> {
        let mut out = Map::new();
        let mut stmt = self
            .store
            .connection
            .prepare("SELECT kind,symbol,last_ms,value,active FROM derivative_state")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (kind, symbol, source_ms, value, active) = row?;
            out.insert(
                format!("{kind}:{symbol}"),
                json!({"source_ms": source_ms, "value": value, "active": active}),
            );
        }
        Ok(Value::Object(out))
    }
    pub fn record_price(
        &mut self,
        book: &OrderBook,
        now: i64,
        data_notifications: bool,
    ) -> StoreResult<usize> {
        book.validate_at(now, self.config.max_age_ms)?;
        let i = book.instrument();
        if i.venue() != "okx"
            || i.kind() != MarketKind::Spot
            || !self.config.symbols.iter().any(|s| s == i.symbol())
        {
            return Err("unexpected price identity".into());
        }
        let symbol = i.symbol();
        let stamp = book.source_ms().unwrap();
        let price = midpoint(book)?;
        let config = &self.config;
        let tx = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let last: Option<i64> = tx.query_row(
            "SELECT MAX(ms) FROM risk_samples WHERE symbol=?",
            [symbol],
            |r| r.get(0),
        )?;
        if last.is_some_and(|v| stamp <= v) {
            return Ok(0);
        }
        let mut count = 0;
        if last.is_some_and(|v| stamp - v > config.max_gap_ms) {
            let gap_ms = stamp - last.unwrap();
            tx.execute("DELETE FROM risk_samples WHERE symbol=?", [symbol])?;
            if config.reliability.is_some() {
                for r in &config.rules {
                    stale_in(
                        &tx,
                        &format!("move:{symbol}:{}", r.window_ms),
                        "move",
                        symbol,
                        stamp,
                        "price_source_gap",
                    )?;
                }
                tx.execute(
                    "UPDATE risk_state SET candidate=active,since_ms=0 WHERE symbol=?",
                    [symbol],
                )?;
            } else {
                tx.execute("DELETE FROM risk_state WHERE symbol=?", [symbol])?;
            }
            let warming = if config.reliability.is_some() {
                tx.query_row(
                    "SELECT since_ms FROM bot_b_price_warmup WHERE symbol=?",
                    [symbol],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            } else {
                None
            };
            if warming.is_none() {
                let mut details = json!({"gap_ms": gap_ms, "last_valid_ms": last});
                details["bot_channel"] = json!("B");
                details["expires_ms"] = json!(stamp + 300000);
                let event = json!({
                    "event_id": format!("engine:bot-b:gap:{symbol}:{stamp}"),
                    "event_type": "SYSTEM",
                    "source": "okx-spot",
                    "strategy": "btc-eth-price-move-v1",
                    "timestamp_ms": stamp,
                    "symbol": symbol,
                    "status": "DATA_GAP_REWARMING",
                    "details": details,
                    "priority": 1,
                    "mode": "MONITOR",
                });
                if data_notifications {
                    count += usize::from(enqueue(&tx, &event, config)?);
                }
            }
            if config.reliability.is_some() {
                tx.execute(
                    "INSERT OR IGNORE INTO bot_b_price_warmup VALUES (?,?)",
                    params![symbol, stamp],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO risk_samples VALUES (?,?,?)",
            params![symbol, stamp, price.python_string()],
        )?;
        let maximum = config.rules.iter().map(|r| r.window_ms).max().unwrap();
        tx.execute(
            "DELETE FROM risk_samples WHERE symbol=? AND ms<?",
            params![symbol, stamp - maximum - config.max_gap_ms],
        )?;
        tx.execute("DELETE FROM risk_samples WHERE symbol=? AND ms NOT IN (SELECT ms FROM risk_samples WHERE symbol=? ORDER BY ms DESC LIMIT 256)",params![symbol,symbol])?;
        for rule in &config.rules {
            let target = stamp - rule.window_ms;
            let baseline: Option<(i64,String)> = tx.query_row("SELECT ms,price FROM risk_samples WHERE symbol=? AND ms<=? ORDER BY ms DESC LIMIT 1",
                params![symbol,target],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let Some((baseline_ms, baseline)) = baseline else {
                continue;
            };
            if target - baseline_ms > config.max_gap_ms {
                continue;
            }
            if rule.window_ms == maximum {
                tx.execute("DELETE FROM bot_b_price_warmup WHERE symbol=?", [symbol])?;
            }
            let value = change(&price, &decimal(&baseline)?)?;
            let prior = tx.query_row("SELECT active,candidate,since_ms,last_alert_ms FROM risk_state WHERE symbol=? AND window=?",
                params![symbol,rule.window_ms],move_state).optional()?.unwrap_or_default();
            let key = format!("move:{symbol}:{}", rule.window_ms);
            let (state, status, evidence) = evaluate_in(
                &tx,
                &key,
                "move",
                symbol,
                &value,
                stamp,
                &Rule::new(
                    decimal(&rule.threshold)?,
                    decimal(&rule.recovery)?,
                    config.confirm_ms,
                )?,
                config.max_gap_ms,
                &rule.window_ms.to_string(),
                false,
                prior,
                config,
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO risk_state VALUES (?,?,?,?,?,?)",
                params![
                    symbol,
                    rule.window_ms,
                    state.active,
                    state.candidate,
                    state.since_ms,
                    state.last_alert_ms
                ],
            )?;
            if let Some(status) = status {
                let mut details = json!({"window_minutes":rule.window_ms/60000,"change_percent":percent(&value),
                    "mid_price_usdt":price.python_string(),"baseline_price_usdt":baseline,"baseline_ms":baseline_ms,
                    "severity":state.active.abs(),"direction":if value>0{"up"}else{"down"},
                    "threshold_percent":percent(&decimal(&rule.threshold)?),"confirmation_ms":config.confirm_ms,
                    "note":"行情观察，不是交易信号"});
                merge(&mut details, evidence);
                let status = status_name(status);
                let event = event(
                    symbol,
                    stamp,
                    status,
                    &format!("move:{}:{status}", rule.window_ms),
                    "okx-spot",
                    "btc-eth-price-move-v1",
                    state.active.abs() == 2,
                    details,
                );
                enqueue(&tx, &event, config)?;
                count += 1;
            }
        }
        tx.commit()?;
        Ok(count)
    }

    pub fn record_metric(&mut self, o: Observation<'_>, rule: &MetricRule) -> StoreResult<bool> {
        let tx = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut changed = false;
        for (source, stamp, digest) in o.versions {
            let prior: Option<(i64,String)> = tx.query_row("SELECT ms,digest FROM derivative_source_versions WHERE kind=? AND symbol=? AND source=?",
                params![o.kind,o.symbol,source],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((previous, hash)) = &prior
                && (stamp < previous || stamp == previous && digest != hash)
            {
                return Err("composite leg version mismatch".into());
            }
            changed |= prior.is_none_or(|(previous, _)| *stamp > previous);
        }
        let prior: Option<(i64,String,String,MoveState)> = tx.query_row("SELECT last_ms,value,context,active,candidate,since_ms,last_alert_ms FROM derivative_state WHERE kind=? AND symbol=?",
            params![o.kind,o.symbol],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,MoveState{active:r.get(3)?,candidate:r.get(4)?,since_ms:r.get(5)?,last_alert_ms:r.get(6)?}))).optional()?;
        let mut previous = prior.as_ref().map(|r| r.3).unwrap_or_default();
        if let Some((last, value, context, _)) = &prior {
            if o.stamp < *last || o.stamp == *last && !changed {
                if o.stamp == *last
                    && ["funding", "stablecoin", "usde"].contains(&o.kind)
                    && o.value != &decimal(value)?
                {
                    return Err("value changed without source time".into());
                }
                return Ok(false);
            }
            if o.stamp - last > rule.max_gap_ms.unwrap_or(self.config.max_gap_ms)
                || o.context != context
            {
                previous.candidate = previous.active;
                previous.since_ms = 0;
            }
        }
        if previous.since_ms == 0 {
            previous.since_ms = o.stamp;
        }
        let (state, status, evidence) = evaluate_in(
            &tx,
            &format!("{}:{}", o.kind, o.symbol),
            o.kind,
            o.symbol,
            o.value,
            o.stamp,
            &Rule::new(
                decimal(&rule.threshold)?,
                decimal(&rule.recovery)?,
                rule.confirm_ms,
            )?,
            rule.max_gap_ms.unwrap_or(self.config.max_gap_ms),
            o.context,
            changed,
            previous,
            &self.config,
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO derivative_state VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                o.kind,
                o.symbol,
                o.stamp,
                o.value.python_string(),
                o.context,
                state.active,
                state.candidate,
                state.since_ms,
                state.last_alert_ms
            ],
        )?;
        for (source, stamp, digest) in o.versions {
            tx.execute(
                "INSERT OR REPLACE INTO derivative_source_versions VALUES (?,?,?,?,?)",
                params![o.kind, o.symbol, source, stamp, digest],
            )?;
        }
        if let Some(status) = status {
            let mut details = json!({"value_percent":percent(o.value),"threshold_percent":percent(&decimal(&rule.threshold)?),
                "confirmation_ms":rule.confirm_ms,"severity":state.active.abs(),"direction":if o.value>=&BigDecimal::from(0){"positive"}else{"negative"}});
            merge(&mut details, evidence);
            merge(&mut details, o.evidence);
            let name = status_name(status);
            let strategy = match o.kind {
                "usde" => "usde-peg-v1".to_owned(),
                "stablecoin" => "stablecoin-depeg-v1".to_owned(),
                _ => format!("btc-eth-{}-v1", o.kind),
            };
            let event = event(
                o.symbol,
                o.stamp,
                &format!("{}_{name}", o.kind.to_uppercase()),
                &format!("{}:{name}", o.kind),
                o.source,
                &strategy,
                state.active.abs() == 2,
                details,
            );
            enqueue(&tx, &event, &self.config)?;
        }
        tx.commit()?;
        Ok(status.is_some())
    }
    pub fn feed_health(
        &mut self,
        symbol: &str,
        good: bool,
        stamp: i64,
        source: &str,
        error_type: &str,
        data_notifications: bool,
    ) -> StoreResult<bool> {
        let tx = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut failures, mut alerted): (i64, i64) = tx
            .query_row(
                "SELECT failures,alerted FROM risk_health WHERE symbol=?",
                [symbol],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        let duration = self
            .config
            .reliability
            .as_ref()
            .map(|p| p.data_recovery_ms)
            .unwrap_or(0);
        let mut recovering = false;
        if duration > 0 && good && alerted != 0 {
            let prior: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT since_ms,last_ms FROM bot_b_feed_recovery WHERE symbol=?",
                    [symbol],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let since = prior
                .filter(|(_, last)| 0 <= stamp - last && stamp - last <= self.config.max_gap_ms)
                .map(|(since, _)| since)
                .unwrap_or(stamp);
            recovering = stamp - since < duration;
            tx.execute(
                "INSERT OR REPLACE INTO bot_b_feed_recovery VALUES (?,?,?)",
                params![symbol, since, stamp],
            )?;
        } else {
            tx.execute("DELETE FROM bot_b_feed_recovery WHERE symbol=?", [symbol])?;
        }
        let prior: Option<(Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT last_valid_ms,failed_since_ms FROM bot_b_feed_details WHERE symbol=?",
                [symbol],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (last_valid, mut failed_since) = prior.unwrap_or((None, None));
        if !good && failed_since.is_none() {
            failed_since = Some(stamp);
        }
        tx.execute(
            "INSERT OR REPLACE INTO bot_b_feed_details VALUES (?,?,?)",
            params![
                symbol,
                if good { Some(stamp) } else { last_valid },
                if good && !recovering {
                    None
                } else {
                    failed_since
                }
            ],
        )?;
        failures = if good { 0 } else { failures + 1 };
        let should_emit =
            (good && alerted != 0 && !recovering) || (!good && failures >= 3 && alerted == 0);
        if should_emit && data_notifications {
            let mut event_details = json!({
                "consecutive_failures": failures,
                "error_type": error_type,
                "last_valid_ms": last_valid,
                "outage_duration_ms": failed_since.map(|since| stamp - since).unwrap_or(0),
                "note": "数据缺口不视为正常行情",
            });
            event_details["bot_channel"] = json!("B");
            event_details["expires_ms"] = json!(stamp + 300000);
            let event = json!({
                "event_id": format!("engine:bot-b:health:{symbol}:{stamp}"),
                "event_type": "SYSTEM",
                "source": source,
                "strategy": "btc-eth-price-move-v1",
                "timestamp_ms": stamp,
                "symbol": symbol,
                "status": if good { "DATA_RECOVERED" } else { "DATA_UNAVAILABLE" },
                "details": event_details,
                "priority": 1,
                "mode": "MONITOR",
            });
            enqueue(&tx, &event, &self.config)?;
        }
        if should_emit {
            alerted = if good { 0 } else { 1 };
        }
        tx.execute(
            "INSERT OR REPLACE INTO risk_health VALUES (?,?,?)",
            params![symbol, failures, alerted],
        )?;
        tx.commit()?;
        Ok(should_emit)
    }

    pub fn invalidate(&mut self, kind: &str, symbol: &str, now: i64) -> StoreResult<()> {
        let tx = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if self.config.reliability.is_some() {
            stale_in(
                &tx,
                &format!("{kind}:{symbol}"),
                kind,
                symbol,
                now,
                "invalid_or_missing_data",
            )?;
        }
        tx.execute(
            "UPDATE derivative_state SET candidate=active,since_ms=0 WHERE kind=? AND symbol=?",
            params![kind, symbol],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn invalidate_price(&mut self, symbol: &str, now: i64) -> StoreResult<()> {
        if self.config.reliability.is_some() {
            for r in &self.config.rules {
                self.store.stale(
                    &format!("move:{symbol}:{}", r.window_ms),
                    "move",
                    symbol,
                    now,
                    "missing_price_data",
                )?;
            }
        }
        Ok(())
    }
    pub fn prune(&mut self, now: i64) -> StoreResult<()> {
        let tx = self.store.connection.transaction()?;
        if let Some(p) = &self.config.reliability {
            tx.execute("DELETE FROM bot_b_history WHERE event_id NOT IN (SELECT event_id FROM bot_b_history ORDER BY ms DESC LIMIT ?)",[p.history_limit])?;
            tx.execute("DELETE FROM bot_b_notice_gate WHERE ms<?", [now - 86400000])?;
        }
        tx.execute("UPDATE notification_outbox SET state='expired' WHERE state='pending' AND event_id LIKE 'engine:bot-b:%' AND json_extract(body,'$.details.expires_ms')<?",[now])?;
        tx.execute("DELETE FROM notification_outbox WHERE state!='pending' AND event_id NOT IN (SELECT event_id FROM notification_outbox WHERE state!='pending' ORDER BY rowid DESC LIMIT 1000)",[])?;
        tx.commit()?;
        Ok(())
    }
}
fn move_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<MoveState> {
    Ok(MoveState {
        active: row.get(0)?,
        candidate: row.get(1)?,
        since_ms: row.get(2)?,
        last_alert_ms: row.get(3)?,
    })
}
fn status_name(s: Status) -> &'static str {
    match s {
        Status::Entered => "ENTERED",
        Status::Escalated => "ESCALATED",
        Status::Recovered => "RECOVERED",
    }
}
fn percent(v: &BigDecimal) -> String {
    mul(v, &BigDecimal::from(100)).python_string()
}
fn merge(target: &mut Value, source: Value) {
    if let Some(map) = source.as_object() {
        for (k, v) in map {
            target[k] = v.clone();
        }
    }
}

fn stale_in(
    db: &Connection,
    key: &str,
    kind: &str,
    symbol: &str,
    now: i64,
    reason: &str,
) -> StoreResult<()> {
    let previous = read(db, key)?;
    if previous
        .as_ref()
        .is_some_and(|s| s.phase == Phase::DataStale)
    {
        return Ok(());
    }
    let last = previous.as_ref().map(|s| s.last_ms);
    write(
        db,
        key,
        kind,
        symbol,
        &previous.unwrap_or_default().stale(now),
    )?;
    db.execute(
        "INSERT OR REPLACE INTO bot_b_gaps VALUES (?,?,?,?,NULL)",
        params![key, now, last, reason],
    )?;
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn evaluate_in(
    db: &Connection,
    key: &str,
    kind: &str,
    symbol: &str,
    value: &BigDecimal,
    stamp: i64,
    rule: &Rule,
    max_gap: i64,
    context: &str,
    equal: bool,
    previous: MoveState,
    config: &Config,
) -> StoreResult<(MoveState, Option<Status>, Value)> {
    if config.reliability.is_some() {
        let prior = read(db, key)?.unwrap_or_default();
        let (next, status) = prior.evaluate(key, value, stamp, rule, max_gap, context, equal)?;
        if stamp < prior.last_ms || stamp == prior.last_ms && !equal {
            return Ok((next.movement, status, json!({})));
        }
        if prior.phase != Phase::DataStale
            && prior.last_ms != 0
            && (stamp - prior.last_ms > max_gap || prior.context != context)
        {
            stale_in(db, key, kind, symbol, stamp, "source_gap_or_context_change")?;
        }
        write(db, key, kind, symbol, &next)?;
        db.execute(
            "UPDATE bot_b_gaps SET recovered_ms=? WHERE key=? AND recovered_ms IS NULL",
            params![stamp, key],
        )?;
        let evidence = json!({"risk_key":key,"episode_id":next.episode_id,"episode_started_ms":next.started_ms,
            "peak_value_percent":next.peak.as_ref().map(percent),"peak_incomplete":next.started_ms.is_none(),
            "episode_duration_ms":next.started_ms.map(|s|stamp-s),"lifecycle":phase_name(next.phase)});
        Ok((next.movement, status, evidence))
    } else {
        let (next, status) = transition(previous, value, rule, stamp, config.cooldown_ms);
        let prior: Option<(Option<i64>, Option<String>)> = db
            .query_row(
                "SELECT started_ms,peak FROM bot_b_episodes WHERE key=?",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (mut start, peak) = prior.unwrap_or((None, None));
        let mut peak = peak.as_deref().map(decimal).transpose()?;
        if status == Some(Status::Entered) {
            start = Some(stamp);
            peak = Some(value.clone());
        } else if (previous.active != 0 || next.active != 0)
            && peak.as_ref().is_none_or(|p| value.abs() > p.abs())
        {
            peak = Some(value.clone());
        }
        if previous.active != 0 || next.active != 0 || status.is_some() {
            db.execute(
                "INSERT OR REPLACE INTO bot_b_episodes VALUES (?,?,?,?)",
                params![
                    key,
                    start,
                    peak.as_ref().map(PythonDecimal::python_string),
                    next.active
                ],
            )?;
        }
        Ok((
            next,
            status,
            json!({"episode_started_ms":start,"peak_incomplete":start.is_none(),
            "peak_value_percent":peak.as_ref().map(percent),"episode_duration_ms":start.map(|s|stamp-s)}),
        ))
    }
}
#[allow(clippy::too_many_arguments)]
fn event(
    symbol: &str,
    stamp: i64,
    status: &str,
    key: &str,
    source: &str,
    strategy: &str,
    critical: bool,
    mut details: Value,
) -> Value {
    details["bot_channel"] = json!("B");
    details["expires_ms"] = json!(stamp + 300000);
    json!({"event_id":format!("engine:bot-b:{key}:{symbol}:{stamp}"),"event_type":"MARKET","source":source,
        "strategy":strategy,"timestamp_ms":stamp,"symbol":symbol,"status":status,"details":details,
        "priority":if critical{0}else{1},"mode":"MONITOR"})
}
// Match Python json.dumps(sort_keys=True, ensure_ascii=False) persisted bytes.
fn event_body(event: &Value) -> StoreResult<String> {
    let compact = serde_json::to_string(event)?;
    let mut result = String::with_capacity(compact.len());
    let (mut quoted, mut escaped) = (false, false);
    for c in compact.chars() {
        result.push(c);
        if quoted {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
        } else if c == '"' {
            quoted = true;
        } else if c == ':' || c == ',' {
            result.push(' ');
        }
    }
    Ok(result)
}
pub(crate) fn enqueue(db: &Connection, event: &Value, config: &Config) -> StoreResult<bool> {
    let id = event["event_id"].as_str().ok_or("missing event identity")?;
    let body = event_body(event)?;
    let existing: Option<String> = db
        .query_row(
            "SELECT body FROM notification_outbox WHERE event_id=?",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        if serde_json::from_str::<Value>(&existing)? != *event {
            return Err("event identity reused".into());
        }
        return Ok(false);
    }
    let stamp = event["timestamp_ms"].as_i64().ok_or("missing event time")?;
    let priority = event["priority"].as_i64().ok_or("missing priority")?;
    let status = event["status"].as_str().ok_or("missing status")?;
    let episode = event["details"]["episode_id"].as_str();
    let gate = episode
        .map(|e| format!("{e}:{status}"))
        .unwrap_or_else(|| id.to_owned());
    if let Some(p) = &config.reliability {
        if let Some(episode) = episode
            && (status.ends_with("RECOVERED") || status.ends_with("ESCALATED"))
        {
            db.execute("UPDATE notification_outbox SET state='superseded' WHERE state='pending' AND json_extract(body,'$.details.episode_id')=?",[episode])?;
        }
        let previous: Option<i64> = db
            .query_row(
                "SELECT ms FROM bot_b_notice_gate WHERE key=?",
                [&gate],
                |r| r.get(0),
            )
            .optional()?;
        if !status.ends_with("ESCALATED")
            && priority != 0
            && previous.is_some_and(|s| stamp - s < p.cooldown_ms)
        {
            return Ok(false);
        }
    }
    db.execute(
        "INSERT INTO notification_outbox(event_id,body,priority) VALUES (?,?,?)",
        params![id, body, priority],
    )?;
    if let Some(p) = &config.reliability {
        db.execute(
            "INSERT OR REPLACE INTO bot_b_notice_gate VALUES (?,?)",
            params![gate, stamp],
        )?;
        db.execute(
            "INSERT OR IGNORE INTO bot_b_history VALUES (?,?,?)",
            params![id, stamp, body],
        )?;
        if priority != 0 && status != "COMMAND_REPLY" {
            db.execute(
                "UPDATE notification_outbox SET next_ms=? WHERE event_id=?",
                params![stamp + p.merge_ms, id],
            )?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_json_matches_python_spacing_without_changing_strings() {
        let value = json!({"z":[1,true,null],"a":"colon:comma,quote\"slash\\newline\n"});
        assert_eq!(
            event_body(&value).unwrap(),
            r#"{"a": "colon:comma,quote\"slash\\newline\n", "z": [1, true, null]}"#
        );
    }
    #[test]
    fn failed_outbox_write_rolls_back_risk_transition() {
        let config = Config::parse(include_bytes!("../config/bot-phase4.toml")).unwrap();
        let rule = config.basis.clone().unwrap();
        let mut engine = Engine::open(Path::new(":memory:"), config).unwrap();
        let value = decimal("0.01").unwrap();
        let observation = |stamp| Observation {
            kind: "basis",
            symbol: "BTC/USDT",
            value: &value,
            stamp,
            context: "okx",
            source: "okx-public",
            evidence: json!({}),
            versions: &[],
        };
        engine.record_metric(observation(100000), &rule).unwrap();
        engine.record_metric(observation(130000), &rule).unwrap();
        engine.store.connection.execute_batch("CREATE TRIGGER reject_event BEFORE INSERT ON notification_outbox BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap();
        assert!(engine.record_metric(observation(160000), &rule).is_err());
        let state = engine.store.get("basis:BTC/USDT").unwrap().unwrap();
        assert_eq!(state.movement.active, 0);
        assert_eq!(state.last_ms, 130000);
        engine
            .store
            .connection
            .execute_batch("DROP TRIGGER reject_event;")
            .unwrap();
        assert!(engine.record_metric(observation(160000), &rule).unwrap());
        let id: String = engine
            .store
            .connection
            .query_row("SELECT event_id FROM notification_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(id, "engine:bot-b:basis:ENTERED:BTC/USDT:160000");
    }
    #[test]
    fn pre_restart_diagnostics_are_suppressed_without_changing_other_pending_rows() {
        let config = Config::parse(include_bytes!("../config/bot-phase4.toml")).unwrap();
        let mut engine = Engine::open(Path::new(":memory:"), config).unwrap();
        let diagnostic = json!({
            "event_id": "engine:bot-b:health:BTC/USDT:100",
            "body": "{\"event_id\":\"engine:bot-b:health:BTC/USDT:100\",\"status\":\"DATA_UNAVAILABLE\"}",
            "priority": 1,
            "state": "pending",
            "attempts": 0,
            "next_ms": 0
        });
        let market = json!({
            "event_id": "engine:bot-b:move:300000:ENTERED:BTC/USDT:100",
            "body": "{\"event_id\":\"engine:bot-b:move:300000:ENTERED:BTC/USDT:100\",\"status\":\"ENTERED\"}",
            "priority": 0,
            "state": "pending",
            "attempts": 0,
            "next_ms": 0
        });
        let db = engine.connection();
        db.execute(
            "INSERT INTO notification_outbox(event_id,body,priority,state,attempts,next_ms) VALUES (?,?,?,?,?,?)",
            params![
                diagnostic["event_id"].as_str().unwrap(),
                diagnostic["body"].as_str().unwrap(),
                diagnostic["priority"].as_i64().unwrap(),
                diagnostic["state"].as_str().unwrap(),
                diagnostic["attempts"].as_i64().unwrap(),
                diagnostic["next_ms"].as_i64().unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO notification_outbox(event_id,body,priority,state,attempts,next_ms) VALUES (?,?,?,?,?,?)",
            params![
                market["event_id"].as_str().unwrap(),
                market["body"].as_str().unwrap(),
                market["priority"].as_i64().unwrap(),
                market["state"].as_str().unwrap(),
                market["attempts"].as_i64().unwrap(),
                market["next_ms"].as_i64().unwrap()
            ],
        )
        .unwrap();
        engine.suppress_pending_diagnostics().unwrap();
        let states = engine
            .connection()
            .prepare("SELECT event_id,state FROM notification_outbox ORDER BY event_id")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            states,
            vec![
                (
                    "engine:bot-b:health:BTC/USDT:100".to_owned(),
                    "suppressed".to_owned()
                ),
                (
                    "engine:bot-b:move:300000:ENTERED:BTC/USDT:100".to_owned(),
                    "pending".to_owned()
                )
            ]
        );
    }
}
