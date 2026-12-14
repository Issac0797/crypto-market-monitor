//! Offline Bot HTML formatter parity: reads event bodies and prints formatted text.
use crypto_market_monitor::bot_format::format_event;
use serde_json::{Value, json};
use std::io::{self, Read};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut body = String::new();
    io::stdin().read_to_string(&mut body)?;
    let events: Vec<Value> = serde_json::from_str(&body)?;
    let mut out = Vec::new();
    for event in events {
        out.push(match format_event(&event) {
            Ok(text) => Value::String(text),
            Err(e) => json!({"error": e.to_string()}),
        });
    }
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}
