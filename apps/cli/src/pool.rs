//! Human-readable pool snapshots or one JSON document per watch iteration.
use crate::api::Api;
use anyhow::Result;
use clap::Args;
use orch_model::{HostLoad, Node};
use serde::Deserialize;
use std::{fmt::Write, io::IsTerminal, time::Duration};

#[derive(Args)]
pub(crate) struct Options {
    /// Refresh continuously. With --json, write one complete object per line.
    #[arg(long)]
    watch: bool,
    /// Seconds between refreshes (default 2).
    #[arg(long, requires = "watch", value_parser = clap::value_parser!(u64).range(1..=3600))]
    interval: Option<u64>,
}

pub(crate) fn execute(api: &Api, options: Options, json: bool) -> Result<i32> {
    loop {
        let response: serde_json::Value = api.get(&["pool"])?;
        if json && options.watch {
            println!("{response}");
        } else if json {
            crate::print_json(&response)?;
        } else {
            let report = render(&serde_json::from_value(response)?)?;
            if options.watch && std::io::stdout().is_terminal() {
                print!("\x1b[2J\x1b[H");
            }
            println!("{report}");
        }
        if !options.watch {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_secs(options.interval.unwrap_or(2)));
    }
}

#[derive(Deserialize)]
struct Report {
    time_ms: u64,
    workers: Vec<Worker>,
    queue: Queue,
    totals: Totals,
}

#[derive(Deserialize)]
struct Queue {
    pending: u64,
    reserved: u64,
    running: u64,
    unknown: u64,
    oldest_wait_ms: Option<u64>,
}

#[derive(Deserialize)]
struct Worker {
    node: Node,
    state: String,
    age_ms: u64,
    load: Option<HostLoad>,
    load_age_ms: Option<u64>,
    #[serde(flatten)]
    budget: Budget,
}

#[derive(Deserialize)]
struct Totals {
    ready: u64,
    unavailable: u64,
    offline: u64,
    #[serde(flatten)]
    budget: Budget,
}

#[derive(Deserialize)]
struct Budget {
    total: Capacity,
    reserved: Capacity,
    free: Capacity,
}

#[derive(Deserialize)]
struct Capacity {
    cpu: u64,
    memory_mb: u64,
    slots: u64,
}

impl Budget {
    fn column(&self, field: fn(&Capacity) -> u64) -> String {
        format!(
            "{}/{}/{}",
            field(&self.free),
            field(&self.reserved),
            field(&self.total)
        )
    }
}

fn age(ms: Option<u64>) -> String {
    match ms {
        None => "-".into(),
        Some(value) if value < 1000 => format!("{value}ms"),
        Some(value) => format!("{}s", value / 1000),
    }
}

// A worker controls its ID and preflight diagnostics. Keep each on one line.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn render(report: &Report) -> Result<String, std::fmt::Error> {
    let mut out = String::new();
    let q = &report.queue;
    let t = &report.totals;
    writeln!(
        out,
        "Workers   {} ready  {} unavailable  {} offline    time_ms={}",
        t.ready, t.unavailable, t.offline, report.time_ms
    )?;
    writeln!(
        out,
        "Queue     {} pending  {} reserved  {} running  {} unknown    oldest wait {}",
        q.pending,
        q.reserved,
        q.running,
        q.unknown,
        age(q.oldest_wait_ms)
    )?;
    writeln!(
        out,
        "Budget    free/reserved/total (total includes offline workers)"
    )?;
    writeln!(
        out,
        "{:<18} {:<12} {:>8} {:>10} {:>20} {:>10}  HOST CPU  HOST MiB USED/TOTAL   SAMPLE AGE",
        "WORKER", "STATE", "SEEN", "CPU", "RAM MiB", "SLOTS"
    )?;
    for w in &report.workers {
        let b = &w.budget;
        write!(
            out,
            "{:<18} {:<12} {:>8} {:>10} {:>20} {:>10}",
            plain(&w.node.id),
            plain(&w.state),
            age(Some(w.age_ms)),
            b.column(|n| n.cpu),
            b.column(|n| n.memory_mb),
            b.column(|n| n.slots)
        )?;
        if let (Some(load), Some(ms)) = (w.load, w.load_age_ms) {
            let memory = format!("{}/{}", load.memory_used_mb, load.memory_total_mb);
            writeln!(
                out,
                "  {:>7.1}%  {:>19}  {:>11}{}",
                load.cpu_percent,
                memory,
                age(Some(ms)),
                if ms >= 30_000 { " stale" } else { "" }
            )?;
        } else {
            writeln!(out, "         -                    -            -")?;
        }
        if let Some(reason) = &w.node.reason {
            writeln!(out, "  {}", plain(reason))?;
        }
    }
    let b = &t.budget;
    write!(
        out,
        "{:<40} {:>10} {:>20} {:>10}",
        "TOTAL",
        b.column(|n| n.cpu),
        b.column(|n| n.memory_mb),
        b.column(|n| n.slots)
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{Options, age, plain};
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        options: Options,
    }

    #[test]
    fn watch_interval_is_bounded() {
        assert!(TestCli::try_parse_from(["pool", "--interval", "1"]).is_err());
        assert!(TestCli::try_parse_from(["pool", "--watch", "--interval", "0"]).is_err());
        let flags = TestCli::try_parse_from(["pool", "--watch", "--interval", "3"]).unwrap();
        assert_eq!(flags.options.interval, Some(3));
    }

    #[test]
    fn ages_and_untrusted_text() {
        assert_eq!(age(None), "-");
        assert_eq!(age(Some(3)), "3ms");
        assert_eq!(age(Some(4567)), "4s");
        assert_eq!(plain("worker\n\x1b[2J"), "worker[2J");
    }

    #[test]
    fn fresh_heartbeat_and_stale_telemetry_are_shown_separately() {
        use serde_json::json;
        let capacity = json!({"cpu": 2, "memory_mb": 4096, "slots": 1});
        let empty = json!({"cpu": 0, "memory_mb": 0, "slots": 0});
        let report = serde_json::from_value(json!({
            "time_ms": 45000,
            "totals": {"ready": 1, "offline": 0, "unavailable": 0,
                "total": capacity, "free": empty, "reserved": capacity},
            "queue": {"pending":0, "reserved":0, "running":1, "unknown":0, "oldest_wait_ms":null},
            "workers": [{
                "node": {"id":"worker-a", "os":"linux", "arch":"amd64", "cpu":2,
                    "memory_mb":4096, "sandbox":true, "reason":null, "toolchains":[]},
                "state":"ready", "age_ms":1500, "load_age_ms":44000,
                "load":{"cpu_percent": 42.0, "memory_total_mb":8192, "memory_used_mb":2000},
                "total":capacity, "free":empty, "reserved":capacity
            }]
        }))
        .unwrap();
        let view = super::render(&report).unwrap();
        for text in ["worker-a", "1s", "0/2/2", "42.0%", "2000/8192", "44s stale"] {
            assert!(view.contains(text), "{view}");
        }
    }
}
