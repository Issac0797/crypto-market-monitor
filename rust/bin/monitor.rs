#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = tokio::task::LocalSet::new()
        .run_until(crypto_market_monitor::runtime::run())
        .await;
    if result.is_err() {
        eprintln!("Monitor unavailable; check configuration, state, or public feeds (redacted).");
        std::process::exit(1);
    }
}
