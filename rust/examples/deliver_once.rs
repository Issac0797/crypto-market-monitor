//! Offline notification queue state-machine parity against Python BotNotificationService.
use crypto_market_monitor::{
    config::Config,
    engine::Engine,
    telegram::{DeliveryOutcome, deliver_once_with},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::PathBuf,
};

#[derive(Deserialize)]
struct Replay {
    config: PathBuf,
    database: PathBuf,
    seed: Vec<Seed>,
    #[serde(default)]
    meta: BTreeMap<String, String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Seed {
    event_id: String,
    body: String,
    priority: i64,
    state: String,
    attempts: i64,
    next_ms: i64,
    #[serde(default)]
    sent_ms: Option<i64>,
    #[serde(default)]
    last_error: Option<String>,
}

#[derive(Deserialize)]
struct Step {
    now: i64,
    ok: bool,
    #[serde(default)]
    code: u16,
    #[serde(default)]
    retry_after: u64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let replay: Replay = serde_json::from_str(&input)?;
    let config = Config::load(&replay.config)?;
    let mut engine = Engine::open(&replay.database, config.clone())?;
    let db = engine.connection();
    for seed in replay.seed {
        db.execute(
            "INSERT INTO notification_outbox(event_id,body,priority,state,attempts,next_ms,sent_ms,last_error) VALUES (?,?,?,?,?,?,?,?)",
            rusqlite::params![
                seed.event_id,
                seed.body,
                seed.priority,
                seed.state,
                seed.attempts,
                seed.next_ms,
                seed.sent_ms,
                seed.last_error
            ],
        )?;
    }
    for (key, value) in replay.meta {
        db.execute(
            "INSERT OR REPLACE INTO notification_meta VALUES (?,?)",
            rusqlite::params![key, value],
        )?;
    }
    let policy = config.reliability.clone().unwrap_or_default();
    let mut results = Vec::new();
    for step in replay.steps {
        let outcome = if step.ok {
            DeliveryOutcome::Delivered
        } else {
            DeliveryOutcome::Failed {
                code: step.code,
                retry_after: step.retry_after,
            }
        };
        results.push(serde_json::json!({
            "processed": deliver_once_with(db, &policy, step.now, outcome)?
        }));
    }
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}
