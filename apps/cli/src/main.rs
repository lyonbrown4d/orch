mod api;
mod commands;
mod dispatch;
mod jobs;
mod monitor;
mod namespace;

use anyhow::Result;
use clap::Parser;
use commands::Cli;
use serde::Serialize;
use serde_json::json;

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    let code = dispatch::execute(cli).unwrap_or_else(|e| {
        if json {
            eprintln!("{}", json!({"error":format!("{e:#}")}));
        } else {
            eprintln!("orch: {e:#}");
        }
        125
    });
    std::process::exit(code);
}
