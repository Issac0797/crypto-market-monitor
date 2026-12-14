use crypto_market_monitor::decimal_math::{PythonDecimal, add, div, mul, sub};
use crypto_market_monitor::models::decimal;
use std::io::{self, BufRead, Write};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let [a, b]: [String; 2] = serde_json::from_str(&line?)?;
        let (a, b) = (decimal(&a)?, decimal(&b)?);
        let result =
            [add(&a, &b), sub(&a, &b), mul(&a, &b), div(&a, &b)?].map(|v| v.python_string());
        serde_json::to_writer(&mut output, &result)?;
        writeln!(output)?;
    }
    Ok(())
}
