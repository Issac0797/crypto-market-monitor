//! Offline JSONL harness. No network, credentials, or production state access.
use crypto_market_monitor::lifecycle::{MoveState, RiskState, Rule, transition};
use crypto_market_monitor::models::decimal;
use serde::Deserialize;
use serde_json::json;
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    value: String,
    stamp: i64,
    #[serde(default)]
    stale: bool,
    #[serde(default)]
    context: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    threshold: String,
    recovery: String,
    confirm_ms: i64,
    max_gap_ms: i64,
    cooldown_ms: i64,
    legacy: bool,
    samples: Vec<Sample>,
}
fn replay(case: Case) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let rule = Rule::new(
        decimal(&case.threshold)?,
        decimal(&case.recovery)?,
        case.confirm_ms,
    )?;
    let mut state = RiskState::default();
    let mut legacy = MoveState::default();
    let mut rows = Vec::new();
    for sample in case.samples {
        if sample.stale {
            state = state.stale(sample.stamp);
            continue;
        }
        let value = decimal(&sample.value)?;
        if case.legacy {
            let (next, status) = transition(legacy, &value, &rule, sample.stamp, case.cooldown_ms);
            legacy = next;
            rows.push(json!({"state": legacy, "status": status}));
        } else {
            match state.evaluate(
                "move:BTC/USDT:300000",
                &value,
                sample.stamp,
                &rule,
                case.max_gap_ms,
                &sample.context,
                false,
            ) {
                Ok((next, status)) => {
                    state = next;
                    rows.push(json!({"state": state.movement, "status": status,
                        "phase": state.phase, "episode_id": state.episode_id,
                        "started_ms": state.started_ms,
                        "peak": state.peak.as_ref().map(ToString::to_string)}));
                }
                Err(_) => rows.push(json!({"error": "invalid_data"})),
            }
        }
    }
    Ok(json!(rows))
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let case: Case = serde_json::from_str(&line?)?;
        serde_json::to_writer(&mut stdout, &replay(case)?)?;
        writeln!(stdout)?;
    }
    Ok(())
}
