//! Isolated SQLite lifecycle parity store, using the existing table layout.
//! This is not a deployment or migration command.
use crate::decimal_math::PythonDecimal;
use crate::lifecycle::{MoveState, Phase, RiskState, Rule, Status};
use crate::models::decimal;
use bigdecimal::BigDecimal;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;
use std::time::Duration;

pub type StoreResult<T> = Result<T, Box<dyn std::error::Error>>;
pub struct Store {
    pub(crate) connection: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notification_meta(key TEXT PRIMARY KEY,value TEXT);
CREATE TABLE IF NOT EXISTS bot_b_risks(
    key TEXT PRIMARY KEY,kind TEXT,symbol TEXT,phase TEXT,active INTEGER,
    candidate INTEGER,since_ms INTEGER,last_ms INTEGER,value TEXT,context TEXT,
    episode_id TEXT,started_ms INTEGER,peak TEXT,last_notice_ms INTEGER,unknown_since_ms INTEGER);
CREATE TABLE IF NOT EXISTS bot_b_gaps(
    key TEXT PRIMARY KEY,since_ms INTEGER,last_ms INTEGER,reason TEXT,recovered_ms INTEGER);
CREATE TABLE IF NOT EXISTS bot_b_history(event_id TEXT PRIMARY KEY,ms INTEGER,body TEXT);
CREATE TABLE IF NOT EXISTS bot_b_notice_gate(key TEXT PRIMARY KEY,ms INTEGER);
";

pub(crate) fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Normal => "NORMAL",
        Phase::Pending => "PENDING",
        Phase::Active => "ACTIVE",
        Phase::Recovering => "RECOVERING",
        Phase::Resolved => "RESOLVED",
        Phase::DataStale => "DATA_STALE",
    }
}
fn parse_phase(value: &str) -> StoreResult<Phase> {
    Ok(match value {
        "NORMAL" => Phase::Normal,
        "PENDING" => Phase::Pending,
        "ACTIVE" => Phase::Active,
        "RECOVERING" => Phase::Recovering,
        "RESOLVED" => Phase::Resolved,
        "DATA_STALE" => Phase::DataStale,
        _ => return Err("unknown persisted lifecycle phase".into()),
    })
}

impl Store {
    /// Caller must own the instance lock. Only open isolated acceptance databases for now.
    pub fn open(path: &Path, fingerprint: &str) -> StoreResult<Self> {
        if fingerprint.len() != 64 || !fingerprint.bytes().all(|v| v.is_ascii_hexdigit()) {
            return Err("invalid configuration fingerprint".into());
        }
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_millis(200))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Check existing binding before creating or changing any schema.
        let has_meta: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='notification_meta')", [], |r| r.get(0))?;
        if has_meta {
            for (key, expected) in [("risk_config", fingerprint), ("bot_channel", "B")] {
                let previous: Option<String> = tx
                    .query_row(
                        "SELECT value FROM notification_meta WHERE key=?",
                        [key],
                        |r| r.get(0),
                    )
                    .optional()?;
                if previous.is_some_and(|v| v != expected) {
                    return Err("state binding mismatch".into());
                }
            }
        }
        tx.execute_batch(SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO notification_meta VALUES ('risk_config',?)",
            [fingerprint],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO notification_meta VALUES ('bot_channel','B')",
            [],
        )?;
        tx.commit()?;
        Ok(Self { connection })
    }
    pub fn get(&self, key: &str) -> StoreResult<Option<RiskState>> {
        read(&self.connection, key)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &mut self,
        key: &str,
        kind: &str,
        symbol: &str,
        value: &BigDecimal,
        stamp: i64,
        rule: &Rule,
        max_gap_ms: i64,
        context: &str,
        allow_equal_stamp: bool,
    ) -> StoreResult<(RiskState, Option<Status>)> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = read(&tx, key)?.unwrap_or_default();
        let (next, status) = previous.evaluate(
            key,
            value,
            stamp,
            rule,
            max_gap_ms,
            context,
            allow_equal_stamp,
        )?;
        if stamp < previous.last_ms || stamp == previous.last_ms && !allow_equal_stamp {
            return Ok((next, status));
        }
        if previous.phase != Phase::DataStale
            && previous.last_ms != 0
            && (stamp - previous.last_ms > max_gap_ms || previous.context != context)
        {
            tx.execute(
                "INSERT OR REPLACE INTO bot_b_gaps VALUES (?,?,?,?,NULL)",
                params![key, stamp, previous.last_ms, "source_gap_or_context_change"],
            )?;
        }
        write(&tx, key, kind, symbol, &next)?;
        tx.execute(
            "UPDATE bot_b_gaps SET recovered_ms=? WHERE key=? AND recovered_ms IS NULL",
            params![stamp, key],
        )?;
        tx.commit()?;
        Ok((next, status))
    }

    pub fn stale(
        &mut self,
        key: &str,
        kind: &str,
        symbol: &str,
        now: i64,
        reason: &str,
    ) -> StoreResult<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = read(&tx, key)?;
        if previous
            .as_ref()
            .is_some_and(|s| s.phase == Phase::DataStale)
        {
            return Ok(());
        }
        let last_ms = previous.as_ref().map(|s| s.last_ms);
        write(
            &tx,
            key,
            kind,
            symbol,
            &previous.unwrap_or_default().stale(now),
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO bot_b_gaps VALUES (?,?,?,?,NULL)",
            params![key, now, last_ms, reason],
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) fn read(db: &Connection, key: &str) -> StoreResult<Option<RiskState>> {
    let mut stmt = db.prepare("SELECT phase,active,candidate,since_ms,last_ms,value,context,episode_id,started_ms,peak,last_notice_ms,unknown_since_ms FROM bot_b_risks WHERE key=?")?;
    let mut rows = stmt.query([key])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let parse = |index| -> StoreResult<Option<BigDecimal>> {
        let value: Option<String> = row.get(index)?;
        Ok(value.as_deref().map(decimal).transpose()?)
    };
    Ok(Some(RiskState {
        phase: parse_phase(&row.get::<_, String>(0)?)?,
        movement: MoveState {
            active: row.get(1)?,
            candidate: row.get(2)?,
            since_ms: row.get(3)?,
            last_alert_ms: row.get(10)?,
        },
        last_ms: row.get(4)?,
        value: parse(5)?,
        context: row.get(6)?,
        episode_id: row.get(7)?,
        started_ms: row.get(8)?,
        peak: parse(9)?,
        unknown_since_ms: row.get(11)?,
    }))
}
pub(crate) fn write(
    db: &Connection,
    key: &str,
    kind: &str,
    symbol: &str,
    state: &RiskState,
) -> StoreResult<()> {
    db.execute(
        "INSERT OR REPLACE INTO bot_b_risks VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            key,
            kind,
            symbol,
            phase_name(state.phase),
            state.movement.active,
            state.movement.candidate,
            state.movement.since_ms,
            state.last_ms,
            state.value.as_ref().map(PythonDecimal::python_string),
            state.context,
            state.episode_id,
            state.started_ms,
            state.peak.as_ref().map(PythonDecimal::python_string),
            state.movement.last_alert_ms,
            state.unknown_since_ms,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistent_lifecycle_and_rejected_binding() {
        let path = std::env::temp_dir().join(format!(
            "cmm-rust-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let fingerprint = "a".repeat(64);
        {
            let mut db = Store::open(&path, &fingerprint).unwrap();
            let rule =
                Rule::new(decimal("0.01").unwrap(), decimal("0.005").unwrap(), 30000).unwrap();
            db.evaluate(
                "basis:BTC/USDT",
                "basis",
                "BTC/USDT",
                &decimal("0.01").unwrap(),
                100000,
                &rule,
                45000,
                "okx",
                false,
            )
            .unwrap();
            let (_, status) = db
                .evaluate(
                    "basis:BTC/USDT",
                    "basis",
                    "BTC/USDT",
                    &decimal("0.01").unwrap(),
                    130000,
                    &rule,
                    45000,
                    "okx",
                    false,
                )
                .unwrap();
            assert_eq!(status, Some(Status::Entered));
            db.stale("basis:BTC/USDT", "basis", "BTC/USDT", 140000, "missing")
                .unwrap();
        }
        assert!(Store::open(&path, &"b".repeat(64)).is_err());
        {
            let db = Store::open(&path, &fingerprint).unwrap();
            let state = db.get("basis:BTC/USDT").unwrap().unwrap();
            assert_eq!(state.phase, Phase::DataStale);
            assert_eq!(state.movement.active, 1);
            assert_eq!(state.last_ms, 130000);
        }
        std::fs::remove_file(path).unwrap();
    }
}
