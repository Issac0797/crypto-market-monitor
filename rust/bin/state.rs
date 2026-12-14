//! Explicit local state maintenance; never stops or deploys a service.
use crypto_market_monitor::operations;
use std::path::PathBuf;
fn run() -> operations::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.len() == 1 && args[0] == "--help" {
        println!(
            "cmm-state check <absolute database>\ncmm-state backup <absolute state root> <absolute new snapshot directory>\ncmm-state restore-empty <absolute snapshot directory> <absolute empty state root>"
        );
        return Ok(());
    }
    let action = args.first().ok_or("state action required")?;
    let paths = args.iter().skip(1).map(PathBuf::from).collect::<Vec<_>>();
    if paths.iter().any(|p| !p.is_absolute()) {
        return Err("absolute paths required".into());
    }
    match (action.as_str(), paths.as_slice()) {
        ("check", [database]) => operations::check_database(database)?,
        ("backup", [root, destination]) => operations::backup(root, destination)?,
        ("restore-empty", [snapshot, root]) => operations::restore(snapshot, root)?,
        _ => return Err("invalid state command; use --help".into()),
    }
    println!("State operation completed");
    Ok(())
}
fn main() {
    if run().is_err() {
        eprintln!(
            "State operation failed; verify paths, locks, integrity and destination emptiness (redacted)"
        );
        std::process::exit(1);
    }
}
