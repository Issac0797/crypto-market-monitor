//! Native monitoring service. Public sampling and Telegram I/O have separate tasks.
use crate::store::StoreResult;
use crate::{
    config::Config,
    engine::Engine,
    feeds::Feeds,
    operations::{InstanceLock, atomic_json},
    public_api::now_ms,
    session,
    telegram::{Telegram, meta},
};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

pub async fn run() -> StoreResult<()> {
    let mut config_path = None;
    let mut root = None;
    let mut once = false;
    let mut telegram = false;
    let mut data_notifications = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config_path = args.next().map(PathBuf::from),
            "--state-dir" => root = args.next().map(PathBuf::from),
            "--once" => once = true,
            "--telegram" => telegram = true,
            "--data-notifications" => data_notifications = true,
            "--help" => {
                println!(
                    "crypto-market-monitor --config <file> --state-dir <absolute directory> [--once] [--telegram] [--data-notifications]"
                );
                return Ok(());
            }
            _ => return Err("unknown monitor option".into()),
        }
    }
    let config = Config::load(&config_path.ok_or("explicit configuration required")?)?;
    let root = root.ok_or("explicit state directory required")?;
    if !root.is_absolute() {
        return Err("absolute state directory required".into());
    }
    let _lock = InstanceLock::acquire(&root.join("service.lock"))?;
    std::fs::create_dir_all(root.join("data"))?;
    let db_path = root.join("data/bot-b.sqlite3");
    let mut engine = Engine::open(&db_path, config.clone())?;
    if !data_notifications {
        engine.suppress_pending_diagnostics()?;
    }
    let mut workers = Vec::new();
    let mut polling_lock = None;
    if telegram && !once {
        let api = Rc::new(Telegram::from_env()?);
        api.verify().await?;
        api.bind(&mut engine)?;
        let mut queue = Engine::open(&db_path, config.clone())?;
        let sender = api.clone();
        workers.push(tokio::task::spawn_local(async move {
            loop {
                if sender.deliver_once(&mut queue).await.is_err() {
                    eprintln!("Notification worker failed (redacted)");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }));
        if config.reliability.as_ref().is_some_and(|p| p.commands) {
            polling_lock = Some(api.start_commands(&root).await?);
            let mut command_engine = Engine::open(&db_path, config.clone())?;
            let command_root = root.clone();
            let started = now_ms();
            workers.push(tokio::task::spawn_local(async move {
                loop {
                    let Ok(offset) = meta(&command_engine.store.connection, "bot_b_update_offset")
                    else {
                        break;
                    };
                    match api.updates(offset).await {
                        Ok(updates) => {
                            if api
                                .process_updates(
                                    &mut command_engine,
                                    &command_root,
                                    &updates,
                                    started,
                                    now_ms(),
                                )
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            if e.code == 409 {
                                eprintln!("Conflicting polling owner; stopped polling");
                                break;
                            }
                            tokio::time::sleep(Duration::from_secs(e.retry_after.clamp(5, 120)))
                                .await;
                        }
                    }
                }
            }));
        }
    }
    let feeds = Feeds::start(&config).map_err(|_| "public feed initialization failed")?;
    let shutdown = crate::systemd::shutdown_signal();
    tokio::pin!(shutdown);
    let result = async {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(if once { 115 } else { 5 });
        // Give bounded public subscriptions a chance to publish before the first snapshot.
        loop {
            let s = feeds.snapshot().await;
            let books_ready = config
                .symbols
                .iter()
                .all(|symbol| s.books.contains_key(&format!("okx:{symbol}")));
            let funding_ready = config.funding.is_none()
                || config.symbols.iter().all(|symbol| {
                    s.funding
                        .get(&format!("{symbol}:USDT"))
                        .is_some_and(|f| now_ms() - f.source_ms <= config.max_age_ms / 2)
                });
            let fiat_ready = config.stablecoin.is_none()
                || ["USDT/USD", "USDC/USD"]
                    .iter()
                    .all(|symbol| s.books.contains_key(&format!("bitstamp:{symbol}")));
            let usde_ready = config.usde.is_none()
                || s.books.contains_key("kraken:USDE/USD")
                || config.usde.as_ref().is_some_and(|u| {
                    u.fallback
                        && s.books
                            .contains_key(&format!("{}:{}", u.cross_venue, u.cross_symbol))
                });
            if books_ready && funding_ready && fiat_ready && usde_ready
                || tokio::time::Instant::now() >= deadline
            {
                break;
            }
            tokio::select! {
                _=tokio::time::sleep(Duration::from_millis(200))=>{},
                result=&mut shutdown=>{result?;return Ok(());}
            }
        }
        let mut interval = tokio::time::interval(Duration::from_secs(config.poll_seconds as u64));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ready = false;
        loop {
            tokio::select! {_=interval.tick()=>{},signal=&mut shutdown=>{signal?;break;}}
            if !feeds.healthy_tasks() || workers.iter().any(|w| w.is_finished()) {
                return Err("background worker stopped".into());
            }
            let snapshot = feeds.snapshot().await;
            let mut report =
                session::process(&mut engine, &snapshot, now_ms(), data_notifications)?;
            report["command_polling"] = serde_json::json!(polling_lock.is_some());
            atomic_json(&root.join("health.json"), &report)?;
            if !once {
                if !ready {
                    crate::systemd::notify("READY=1")?;
                    ready = true;
                }
                crate::systemd::notify("WATCHDOG=1")?;
                let source = db_path.clone();
                let destination = root.join("backups");
                let backup = tokio::task::spawn_blocking(move || {
                    crate::operations::backup_if_due(&source, &destination, now_ms())
                        .map_err(|_| "online backup failed")
                })
                .await?;
                if backup.is_err() {
                    eprintln!("Online backup failed; existing snapshots retained (redacted)");
                }
            }
            println!("{report}");
            if once {
                if report["status"] != "sampling" {
                    return Err("public feed check failed".into());
                }
                break;
            }
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    let _ = crate::systemd::notify("STOPPING=1");
    feeds.close().await;
    for task in &workers {
        task.abort();
    }
    for task in workers {
        let _ = task.await;
    }
    drop(polling_lock);
    if !once {
        atomic_json(
            &root.join("health.json"),
            &serde_json::json!({"status":"stopped","updated_ms":now_ms()}),
        )?;
    }
    result
}
