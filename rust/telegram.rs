//! Explicit opt-in Telegram transport. Errors never contain token-bearing URLs or chat IDs.
use crate::bot_format::{format_event, python_repr, python_str, time as format_time};
use crate::config::{Config, Reliability};
use crate::decimal_math::{PythonDecimal, mul};
use crate::engine::{Engine, enqueue};
use crate::models::decimal;
use crate::operations::InstanceLock;
use crate::public_api::now_ms;
use crate::store::StoreResult;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

#[derive(Debug)]
pub struct Failure {
    pub code: u16,
    pub retry_after: u64,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Telegram request failed (redacted)")
    }
}
impl std::error::Error for Failure {}
fn failed() -> Failure {
    Failure {
        code: 0,
        retry_after: 0,
    }
}
pub struct Telegram {
    client: reqwest::Client,
    token: String,
    chat: i64,
    bot_id: String,
}
impl Telegram {
    /// Call only after the user explicitly selects --telegram.
    pub fn from_env() -> Result<Self, Failure> {
        let canonical = "CRYPTO_MARKET_MONITOR_TELEGRAM_";
        let legacy = "CQL_TELEGRAM_B_";
        let prefix = if std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with(canonical))
        {
            canonical
        } else {
            legacy
        };
        let read = |suffix: &str| std::env::var(format!("{prefix}{suffix}")).map_err(|_| failed());
        let token = read("TOKEN")?;
        let chat = read("CHAT_ID")?.parse::<i64>().map_err(|_| failed())?;
        let allowed = read("ALLOWED_CHAT_IDS")?
            .split(',')
            .map(|s| s.trim().parse::<i64>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| failed())?;
        let (bot_id, secret) = token.split_once(':').ok_or_else(failed)?;
        if chat == 0
            || !allowed.contains(&chat)
            || bot_id.is_empty()
            || !bot_id.bytes().all(|b| b.is_ascii_digit())
            || secret.is_empty()
            || !secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(failed());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(25))
            .build()
            .map_err(|_| failed())?;
        let bot_id = bot_id.to_owned();
        Ok(Self {
            client,
            token,
            chat,
            bot_id,
        })
    }
    async fn rpc(&self, method: &str, args: Value) -> Result<Value, Failure> {
        if !["getMe", "getWebhookInfo", "getUpdates", "sendMessage"].contains(&method) {
            return Err(failed());
        }
        let deadline = if method == "getUpdates" { 25 } else { 5 };
        let mut response = self
            .client
            .post(format!(
                "https://api.telegram.org/bot{}/{method}",
                self.token
            ))
            .timeout(Duration::from_secs(deadline))
            .json(&args)
            .send()
            .await
            .map_err(|_| failed())?;
        let code = response.status().as_u16();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
            if bytes.len() + chunk.len() > 262144 {
                return Err(failed());
            }
            bytes.extend_from_slice(&chunk);
        }
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| Failure {
            code,
            retry_after: 0,
        })?;
        if !(200..300).contains(&code) || data["ok"] != true {
            return Err(Failure {
                code: data["error_code"]
                    .as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .unwrap_or(code),
                retry_after: data["parameters"]["retry_after"]
                    .as_u64()
                    .unwrap_or(0)
                    .min(86400),
            });
        }
        data.get("result").cloned().ok_or_else(failed)
    }
    pub async fn verify(&self) -> Result<(), Failure> {
        let user = self.rpc("getMe", json!({})).await?;
        let expected_id = self.bot_id.parse::<u64>().map_err(|_| failed())?;
        if user["is_bot"] != true
            || user["id"].as_u64() != Some(expected_id)
            || user["username"].as_str().is_none_or(str::is_empty)
        {
            return Err(failed());
        }
        Ok(())
    }
    pub fn bind(&self, engine: &mut Engine) -> StoreResult<()> {
        let route = format!("telegram:B:bot:{}:chat:{}", self.bot_id, self.chat);
        let tx = engine
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT value FROM notification_meta WHERE key='destination'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if old
            .as_ref()
            .is_some_and(|v| v != &route && v != "injected-sender")
        {
            return Err("notification destination mismatch (redacted)".into());
        }
        tx.execute(
            "INSERT OR REPLACE INTO notification_meta VALUES ('destination',?)",
            [route],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub async fn send(&self, text: &str) -> Result<(), Failure> {
        let cleaned = text.replace(&self.token, "[REDACTED]");
        if cleaned.encode_utf16().count() > 3900 {
            return Err(failed());
        }
        let response = self
            .rpc("sendMessage", json!({"chat_id":self.chat,"text":cleaned}))
            .await?;
        if response["chat"]["id"].as_i64() != Some(self.chat)
            || response["message_id"].as_i64().is_none_or(|n| n <= 0)
        {
            return Err(failed());
        }
        Ok(())
    }
    pub async fn start_commands(&self, root: &Path) -> StoreResult<InstanceLock> {
        let runtime = Path::new("/run/crypto-market-monitor");
        let locks = if runtime.is_dir() { runtime } else { root };
        let lock = InstanceLock::acquire(&locks.join(format!("poll-{}.lock", self.bot_id)))?;
        let info = self.rpc("getWebhookInfo", json!({})).await?;
        if info["url"].as_str().is_none_or(|s| !s.is_empty()) {
            return Err("existing or unknown webhook; polling refused".into());
        }
        Ok(lock)
    }
    pub async fn updates(&self, offset: i64) -> Result<Value, Failure> {
        self.rpc(
            "getUpdates",
            json!({"offset":offset,"timeout":20,"limit":20,"allowed_updates":["message"]}),
        )
        .await
    }
    pub fn process_updates(
        &self,
        engine: &mut Engine,
        root: &Path,
        updates: &Value,
        started: i64,
        now: i64,
    ) -> StoreResult<()> {
        let mut updates = updates.as_array().ok_or("invalid update envelope")?.clone();
        updates.sort_by_key(|u| u["update_id"].as_i64().unwrap_or(-1));
        let tx = engine
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut offset = meta(&tx, "bot_b_update_offset")?;
        for update in updates {
            let Some(uid) = update["update_id"]
                .as_i64()
                .filter(|u| *u >= offset && *u < i64::MAX)
            else {
                continue;
            };
            let message = &update["message"];
            let fresh = message["date"]
                .as_i64()
                .and_then(|n| n.checked_mul(1000))
                .is_some_and(|n| n >= started - 5000 && n <= now + 1000);
            if message["chat"]["id"].as_i64() == Some(self.chat)
                && fresh
                && let Some(text) = message["text"].as_str().filter(|s| s.starts_with('/'))
            {
                let command = text
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .split('@')
                    .next()
                    .unwrap_or("")
                    .to_lowercase();
                let reply = reply(&tx, &engine.config, root, &command, now)?;
                let event = json!({"event_id":format!("engine:bot-b:command:{uid}"),"event_type":"SYSTEM","source":"Bot",
                    "strategy":"read-only-commands-v1","timestamp_ms":now,"symbol":"Bot","status":"COMMAND_REPLY",
                    "details":{"bot_channel":"B","expires_ms":now+60000,"reply":reply},"priority":2,"mode":"MONITOR"});
                enqueue(&tx, &event, &engine.config)?;
            }
            offset = offset.max(uid + 1);
        }
        tx.execute(
            "INSERT OR REPLACE INTO notification_meta VALUES ('bot_b_update_offset',?)",
            [offset.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub async fn deliver_once(&self, engine: &mut Engine) -> StoreResult<bool> {
        let policy = engine.config.reliability.clone().unwrap_or_default();
        let now = now_ms();
        let Some((selected, text)) = prepare_delivery(&mut engine.store.connection, &policy, now)?
        else {
            return Ok(false);
        };
        let result = self.send(&text).await;
        let now = now_ms();
        finish_delivery(
            &mut engine.store.connection,
            &policy,
            now,
            &selected,
            &result,
        )?;
        Ok(true)
    }
}
pub(crate) fn meta(db: &Connection, key: &str) -> StoreResult<i64> {
    let value: Option<String> = db
        .query_row(
            "SELECT value FROM notification_meta WHERE key=?",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.map(|v| v.parse()).transpose()?.unwrap_or(0))
}
fn format_batch(selected: &[(String, Value, i64)]) -> StoreResult<String> {
    let mut texts = Vec::with_capacity(selected.len());
    for (_, event, _) in selected {
        texts.push(format_event(event)?);
    }
    Ok(texts.join("\n\n━━━━━━━━━━━━━━\n\n"))
}

pub enum DeliveryOutcome {
    Delivered,
    Failed { code: u16, retry_after: u64 },
}

type SelectedEvent = (String, Value, i64);

fn prepare_delivery(
    db: &mut Connection,
    policy: &Reliability,
    now: i64,
) -> StoreResult<Option<(Vec<SelectedEvent>, String)>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE notification_outbox SET state='failed',last_error='exhausted' WHERE state='pending' AND attempts>=?",
        [policy.max_attempts],
    )?;
    tx.execute(
        "UPDATE notification_outbox SET state='retired' WHERE state='pending' AND event_id LIKE 'monitor:%'",
        [],
    )?;
    if now < meta(&tx, "next_send_ms")? || now < meta(&tx, "delivery_lease_ms")? {
        tx.commit()?;
        return Ok(None);
    }
    let first = loop {
        let row: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT event_id,body,attempts FROM notification_outbox WHERE state='pending' AND next_ms<=? AND event_id NOT LIKE 'implication:%' ORDER BY priority,rowid LIMIT 1",
                [now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((id, body, attempts)) = row else {
            tx.commit()?;
            return Ok(None);
        };
        if !id.starts_with("engine:") {
            break (id, body, attempts);
        }
        let event: Value = serde_json::from_str(&body)?;
        if let Some(expiry) = event["details"]["expires_ms"].as_i64()
            && now <= expiry
        {
            break (id, body, attempts);
        }
        tx.execute(
            "UPDATE notification_outbox SET state='expired' WHERE event_id=?",
            [&id],
        )?;
    };
    let (first_id, first_body, first_attempts) = first;
    let first_event: Value = serde_json::from_str(&first_body)?;
    let mut selected = vec![(first_id.clone(), first_event, first_attempts)];
    if policy.max_batch > 1
        && selected[0].1["priority"].as_i64() != Some(0)
        && selected[0].1["status"].as_str() != Some("COMMAND_REPLY")
    {
        let mut stmt = tx.prepare(
            "SELECT event_id,body,attempts FROM notification_outbox WHERE state='pending' AND next_ms<=? AND event_id!=? ORDER BY priority,rowid LIMIT 50",
        )?;
        let rows = stmt.query_map(params![now, &first_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (id, body, attempts) = row?;
            let event: Value = serde_json::from_str(&body)?;
            let first = &selected[0].1;
            if ["source", "status", "priority"]
                .iter()
                .all(|k| event[k] == first[k])
                && now <= event["details"]["expires_ms"].as_i64().unwrap_or(0)
            {
                tx.execute(
                    "UPDATE notification_outbox SET next_ms=? WHERE event_id=?",
                    params![now + 10000, &id],
                )?;
                selected.push((id, event, attempts));
            }
            if selected.len() >= policy.max_batch as usize {
                break;
            }
        }
    }
    let mut text = format_batch(&selected)?;
    if text.encode_utf16().count() > 3900 {
        selected.truncate(1);
        text = format_batch(&selected)?;
    }
    for (key, value) in [
        ("next_send_ms", now + 3100),
        ("delivery_lease_ms", now + 10000),
    ] {
        tx.execute(
            "INSERT OR REPLACE INTO notification_meta VALUES (?,?)",
            params![key, value.to_string()],
        )?;
    }
    tx.commit()?;
    Ok(Some((selected, text)))
}

fn finish_delivery(
    db: &mut Connection,
    policy: &Reliability,
    now: i64,
    selected: &[SelectedEvent],
    result: &Result<(), Failure>,
) -> StoreResult<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let maximum = selected
        .iter()
        .map(|(_, _, a)| a + 1)
        .max()
        .unwrap_or(1)
        .clamp(0, 10);
    let mut delay = (1000_i64 * 2_i64.pow(maximum as u32)).min(60000);
    if let Err(error) = result {
        delay = delay.max(error.retry_after as i64 * 1000);
        if error.retry_after > 0 {
            tx.execute(
                "INSERT OR REPLACE INTO notification_meta VALUES ('next_send_ms',?)",
                [(now + delay).to_string()],
            )?;
        }
    }
    for (id, _, attempts) in selected {
        match result {
            Ok(()) => {
                tx.execute(
                    "UPDATE notification_outbox SET state='sent',sent_ms=?,last_error=NULL WHERE event_id=?",
                    params![now, id],
                )?;
            }
            Err(error) => {
                let failed = attempts + 1 >= policy.max_attempts
                    || [400, 401, 403, 404].contains(&error.code);
                tx.execute(
                    "UPDATE notification_outbox SET attempts=?,next_ms=?,state=?,last_error=? WHERE event_id=?",
                    params![
                        attempts + 1,
                        now + delay,
                        if failed { "failed" } else { "pending" },
                        if failed { "permanent_or_exhausted" } else { "delivery_failed" },
                        id
                    ],
                )?;
            }
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO notification_meta VALUES ('delivery_lease_ms','0')",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn deliver_once_with(
    db: &mut Connection,
    policy: &Reliability,
    now: i64,
    outcome: DeliveryOutcome,
) -> StoreResult<bool> {
    let Some((selected, _)) = prepare_delivery(db, policy, now)? else {
        return Ok(false);
    };
    let result = match outcome {
        DeliveryOutcome::Delivered => Ok(()),
        DeliveryOutcome::Failed { code, retry_after } => Err(Failure { code, retry_after }),
    };
    finish_delivery(db, policy, now, &selected, &result)?;
    Ok(true)
}

fn reply(db: &Connection, c: &Config, root: &Path, command: &str, now: i64) -> StoreResult<String> {
    Ok(match command {
        "/status" => match std::fs::read(root.join("health.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        {
            Some(h) => {
                let status = h
                    .get("status")
                    .map(python_str)
                    .unwrap_or_else(|| "unknown".to_owned());
                let age = ((now - h["updated_ms"].as_i64().unwrap_or(0)).max(0)) / 1000;
                let basis = h
                    .get("basis_feed")
                    .map(python_str)
                    .unwrap_or_else(|| "{}".to_owned());
                let stable = h
                    .get("stablecoin_feed")
                    .map(python_str)
                    .unwrap_or_else(|| "{}".to_owned());
                let usde = h
                    .get("usde_feed")
                    .and_then(|v| v.get("status"))
                    .map(python_str)
                    .unwrap_or_else(|| "unknown".to_owned());
                let funding = h
                    .get("funding_feed")
                    .and_then(|v| v.as_object())
                    .map(|items| {
                        let mut map = serde_json::Map::new();
                        for (key, item) in items {
                            map.insert(
                                key.clone(),
                                item.get("status").cloned().unwrap_or(Value::Null),
                            );
                        }
                        python_repr(&Value::Object(map))
                    })
                    .unwrap_or_else(|| "{}".to_owned());
                format!(
                    "Bot：{status}；快照年龄{age}秒\n现货/基差：{basis}\n稳定币：{stable}\nUSDe：{usde}\n资金费：{funding}"
                )
            }
            None => "Bot：健康快照尚不可用；相关状态未知".into(),
        },
        "/risks" => {
            let mut q=db.prepare("SELECT symbol,kind,phase,value FROM bot_b_risks WHERE active!=0 OR phase IN ('PENDING','DATA_STALE') LIMIT 15")?;
            let lines = q
                .query_map([], |r| {
                    Ok(format!(
                        "{} | {} | {} | {}",
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?
                            .unwrap_or_else(|| "None".into())
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if lines.is_empty() {
                "当前没有已记录的持续风险".into()
            } else {
                format!("当前风险/未知状态：\n{}", lines.join("\n"))
            }
        }
        "/history" => {
            let mut q=db.prepare("SELECT body FROM bot_b_history WHERE json_extract(body,'$.status')!='COMMAND_REPLY' ORDER BY ms DESC LIMIT 5")?;
            let rows = q
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut lines = Vec::new();
            for row in rows {
                let e: Value = serde_json::from_str(&row)?;
                lines.push(format!(
                    "{} {} {}",
                    format_time(e.get("timestamp_ms")),
                    e["symbol"].as_str().unwrap_or(""),
                    e["status"].as_str().unwrap_or("")
                ));
            }
            if lines.is_empty() {
                "暂无历史事件".into()
            } else {
                format!("近期事件：\n{}", lines.join("\n"))
            }
        }
        "/settings" => {
            let pct = |value: &str| -> StoreResult<String> {
                Ok(format!(
                    "{}%",
                    mul(&decimal(value)?, &100.into()).python_string()
                ))
            };
            let prices = c
                .rules
                .iter()
                .map(|r| {
                    format!(
                        "({}, '{}')",
                        r.window_ms / 60000,
                        pct(&r.threshold).unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let basis = match &c.basis {
                Some(r) => pct(&r.threshold)?,
                None => "关闭%".to_owned(),
            };
            let funding = match &c.funding {
                Some(r) => pct(&r.threshold)?,
                None => "关闭%".to_owned(),
            };
            let stable = match &c.stablecoin {
                Some(r) => pct(&r.threshold)?,
                None => "关闭%".to_owned(),
            };
            let usde = match &c.usde {
                Some(u) => pct(&u.threshold)?,
                None => "关闭%".to_owned(),
            };
            let reliability = c.reliability.clone().unwrap_or_default();
            format!(
                "价格：[{prices}]\n基差：{basis}\n预计资金费8h：{funding}\nUSDT/USDC：{stable}\nUSDe：{usde}\n最多发送尝试：{}；同事件冷却：{}分钟\n只读查询；不提供远程交易或修改配置",
                reliability.max_attempts,
                reliability.cooldown_ms / 60000
            )
        }
        _ => "支持：/status /risks /history /settings（只读）".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn commands_reject_unbound_stale_and_duplicate_updates() {
        let c = Config::parse(include_bytes!("../config/bot-phase4.toml")).unwrap();
        let mut engine = Engine::open(Path::new(":memory:"), c).unwrap();
        let api = Telegram {
            client: reqwest::Client::new(),
            token: "7:test".into(),
            chat: 17,
            bot_id: "7".into(),
        };
        let updates = json!([
            {"update_id":1,"message":{"chat":{"id":18},"date":100,"text":"/status"}},
            {"update_id":2,"message":{"chat":{"id":17},"date":90,"text":"/settings"}},
            {"update_id":3,"message":{"chat":{"id":17},"date":100,"text":"/settings"}}
        ]);
        api.process_updates(&mut engine, Path::new("."), &updates, 100000, 100000)
            .unwrap();
        api.process_updates(&mut engine, Path::new("."), &updates, 100000, 100000)
            .unwrap();
        let count: i64 = engine
            .store
            .connection
            .query_row("SELECT COUNT(*) FROM notification_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            meta(&engine.store.connection, "bot_b_update_offset").unwrap(),
            4
        );
        let id: String = engine
            .store
            .connection
            .query_row("SELECT event_id FROM notification_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(id, "engine:bot-b:command:3");
    }

    #[test]
    fn command_replies_match_python_bot_commands() {
        let config = Config::parse(include_bytes!("../config/bot-phase4.toml")).unwrap();
        let root = std::env::temp_dir().join(format!(
            "cmm-reply-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("data").join("bot-b.sqlite3");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let engine = Engine::open(&db_path, config.clone()).unwrap();
        engine
            .store
            .connection
            .execute(
                "INSERT INTO bot_b_risks (key,kind,symbol,phase,active,value) VALUES (?,?,?,?,?,?)",
                params!["basis:BTC/USDT", "basis", "BTC/USDT", "ACTIVE", 1, "0.01"],
            )
            .unwrap();
        engine
            .store
            .connection
            .execute(
                "INSERT INTO bot_b_history VALUES (?,?,?)",
                params![
                    "e1",
                    1800000000000_i64,
                    r#"{"event_id":"e1","event_type":"MARKET","source":"okx-spot","strategy":"btc-eth-price-move-v1","timestamp_ms":1800000000000,"symbol":"BTC/USDT","status":"ENTERED","details":{"bot_channel":"B"},"priority":1,"mode":"MONITOR"}"#
                ],
            )
            .unwrap();
        engine
            .store
            .connection
            .execute(
                "INSERT INTO bot_b_history VALUES (?,?,?)",
                params![
                    "e2",
                    1800000010000_i64,
                    r#"{"event_id":"e2","event_type":"MARKET","source":"okx-spot","strategy":"btc-eth-price-move-v1","timestamp_ms":1800000010000,"symbol":"ETH/USDT","status":"RECOVERED","details":{"bot_channel":"B"},"priority":1,"mode":"MONITOR"}"#
                ],
            )
            .unwrap();
        let health = json!({
            "status": "sampling",
            "updated_ms": 1800000000000_i64,
            "basis_feed": {"BTC/USDT": "fresh", "ETH/USDT": "fresh"},
            "stablecoin_feed": {"USDT/USD": "fresh", "USDC/USD": "fresh"},
            "usde_feed": {"status": "fresh"},
            "funding_feed": {
                "BTC/USDT:USDT": {"status": "fresh"},
                "ETH/USDT:USDT": {"status": "fresh"}
            }
        });
        std::fs::write(
            root.join("health.json"),
            serde_json::to_string(&health).unwrap(),
        )
        .unwrap();
        let now = 1800000001000_i64;
        let db = &engine.store.connection;
        assert_eq!(
            reply(db, &config, &root, "/status", now).unwrap(),
            "Bot：sampling；快照年龄1秒\n现货/基差：{'BTC/USDT': 'fresh', 'ETH/USDT': 'fresh'}\n稳定币：{'USDC/USD': 'fresh', 'USDT/USD': 'fresh'}\nUSDe：fresh\n资金费：{'BTC/USDT:USDT': 'fresh', 'ETH/USDT:USDT': 'fresh'}"
        );
        assert_eq!(
            reply(db, &config, &root, "/risks", now).unwrap(),
            "当前风险/未知状态：\nBTC/USDT | basis | ACTIVE | 0.01"
        );
        assert_eq!(
            reply(db, &config, &root, "/history", now).unwrap(),
            "近期事件：\n2027-01-15 16:00:10 UTC+8 ETH/USDT RECOVERED\n2027-01-15 16:00:00 UTC+8 BTC/USDT ENTERED"
        );
        assert_eq!(
            reply(db, &config, &root, "/settings", now).unwrap(),
            "价格：[(5, '1.00%'), (15, '5.00%')]\n基差：1.00%\n预计资金费8h：0.100%\nUSDT/USDC：0.500%\nUSDe：0.500%\n最多发送尝试：5；同事件冷却：45分钟\n只读查询；不提供远程交易或修改配置"
        );
        assert_eq!(
            reply(db, &config, &root, "/help", now).unwrap(),
            "支持：/status /risks /history /settings（只读）"
        );
        drop(engine);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
