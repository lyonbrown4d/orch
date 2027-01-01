use crate::api::{Api, Role, send};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::Value;
use std::{
    thread,
    time::{Duration, Instant},
};

#[derive(Args)]
pub struct Ready {
    /// Retry until the controller has elected a leader.
    #[arg(long)]
    wait: bool,
    #[arg(long, default_value = "30s", value_parser = duration)]
    timeout: Duration,
}

#[derive(Args)]
pub struct WaitApp {
    name: String,
    #[arg(long = "for", default_value = "running")]
    state: String,
    #[arg(long,default_value="2m",value_parser=duration)]
    timeout: Duration,
}

#[derive(Subcommand)]
pub enum Describe {
    App {
        name: String,
    },
    Node {
        name: String,
    },
    Workload {
        name: String,
        #[arg(long)]
        app: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum List {
    Jobs,
    Nodes,
    Events,
    Apps,
    Assignments,
    Workloads,
    Routes,
}

#[derive(Args)]
pub struct Watch {
    #[arg(value_enum, default_value = "events")]
    resource: List,
    /// Print this many snapshots. Zero means continuously.
    #[arg(long, default_value_t = 0)]
    count: u32,
    #[arg(long,default_value="2s",value_parser=duration)]
    interval: Duration,
}

pub(crate) fn duration(s: &str) -> Result<Duration, String> {
    let (digits, factor) = if let Some(m) = s.strip_suffix('m') {
        (m, 60)
    } else {
        (s.strip_suffix('s').unwrap_or(s), 1)
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(factor))
        .filter(|secs| (1..=86400).contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| "expected 1s to 1440m (plain seconds also accepted)".into())
}

impl Describe {
    pub fn get(self, api: &Api) -> Result<Value> {
        match self {
            Self::App { name } => api.get(&["apps", &name]),
            Self::Workload { name, app } => api.get(&["workloads", &app, &name, "status"]),
            Self::Node { name } => api
                .get::<Vec<Value>>(&["nodes"])?
                .into_iter()
                .find(|v| v["id"].as_str() == Some(name.as_str()))
                .with_context(|| format!("no active node named {name}")),
        }
    }
}

impl Watch {
    pub fn role(&self) -> Role {
        match self.resource {
            List::Jobs | List::Nodes => Role::Compute,
            _ => Role::Admin,
        }
    }

    pub fn run(self, api: &Api) -> Result<i32> {
        let endpoint = self.resource.to_possible_value().unwrap();
        for step in 1u64.. {
            let result = api.list(endpoint.get_name())?;
            println!("{result}");
            if step == u64::from(self.count) {
                break;
            }
            thread::sleep(self.interval);
        }
        Ok(0)
    }
}

impl Ready {
    pub fn get(self, api: &Api) -> Result<Value> {
        if !self.wait {
            return api.get(&["ready"]);
        }
        let deadline = Instant::now() + self.timeout;
        loop {
            let req = api.request(Method::GET, &["ready"])?.timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            );
            let reason = match send::<Value>(req) {
                Ok(v) if v["ready"] == true => return Ok(v),
                Ok(_) => "not ready".to_owned(),
                Err(e) => format!("{e:#}"),
            };
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "readiness timed out: {reason}");
            thread::sleep(left.min(Duration::from_millis(500)));
        }
    }
}

impl WaitApp {
    pub fn get(self, api: &Api) -> Result<Value> {
        let deadline = Instant::now() + self.timeout;
        loop {
            let req = api.request(Method::GET, &["apps", &self.name])?.timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            );
            let view: Value = send(req)?;
            let state = view["state"].as_str().context("missing app state")?;
            if state == self.state {
                return Ok(view);
            }
            if state == "degraded" {
                bail!("app {} degraded: {}", self.name, view["errors"])
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !left.is_zero(),
                "{} remained {state}, expected {}",
                self.name,
                self.state
            );
            thread::sleep(left.min(Duration::from_millis(500)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deadlines_are_bounded() {
        assert_eq!(duration("2m").unwrap(), Duration::from_secs(120));
        for bad in ["0s", "2000m", "-1", "1.5h"] {
            assert!(duration(bad).is_err())
        }
    }
}
