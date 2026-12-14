//! CPU-only legacy transition benchmark; excludes network and confirmation waits.
use crypto_market_monitor::lifecycle::{MoveState, Rule, transition};
use crypto_market_monitor::models::decimal;
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let rule = Rule::new(decimal("0.01").unwrap(), decimal("0.005").unwrap(), 30000).unwrap();
    let values: Vec<_> = ["0", "0.01", "0.02", "-0.03", "0.005", "0.009"]
        .iter()
        .map(|v| decimal(v).unwrap())
        .collect();
    let mut state = MoveState::default();
    let iterations = 1_000_000_u64;
    let start = Instant::now();
    for index in 0..iterations {
        let value = &values[((index / 4) % 6) as usize];
        let (next, status) = transition(
            black_box(state),
            black_box(value),
            black_box(&rule),
            1_800_000_000_000 + index as i64 * 15000,
            900000,
        );
        state = next;
        black_box(status);
    }
    println!(
        "{}",
        serde_json::json!({"iterations":iterations,
        "elapsed_ns": start.elapsed().as_nanos(), "final_state":state})
    );
}
