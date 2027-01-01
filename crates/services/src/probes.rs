//! Phase-specific service probes. The worker samples these only while it holds
//! the assignment lock. Restarts remain a decision of the elected scheduler.
mod monitor;
#[cfg(test)]
mod tests;

use crate::{DriverResponse, Workload};
use monitor::{Monitor, Status};
use orch_drivers::{Driver, Spec};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Health {
    pub startup: Option<Probe>,
    pub readiness: Option<Probe>,
    pub liveness: Option<Probe>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Probe {
    pub port: u16,
    pub path: String,
    pub exec: Vec<String>,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub retries: u32,
    pub start_period_ms: u64,
}

impl Probe {
    fn spec(&self, base: &Spec) -> Spec {
        Spec {
            health_path: self.path.clone(),
            health_exec: self.exec.clone(),
            ..base.clone()
        }
    }

    fn validate(&self, base: &Spec) -> Result<(), String> {
        if (self.port == 0) == self.exec.is_empty() {
            return Err("choose exactly one of port or exec".into());
        }
        if self.interval_ms > 86_400_000 || self.start_period_ms > 86_400_000 {
            return Err("probe interval and start period cannot exceed one day".into());
        }
        if self.timeout_ms > 60_000 || self.retries > 1000 {
            return Err("probe timeout exceeds 60000 ms or retries exceeds 1000".into());
        }
        // Use exactly the same path, runtime and command rules as the driver.
        self.spec(base).validate()
    }

    fn timeout(&self) -> Duration {
        if self.timeout_ms == 0 {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(self.timeout_ms)
        }
    }
}

impl Health {
    pub(crate) fn enabled(&self) -> bool {
        self.startup.is_some() || self.readiness.is_some() || self.liveness.is_some()
    }

    pub(crate) fn validate(&self, w: &Workload) -> Result<(), String> {
        if self.enabled()
            && (w.health_port != 0
                || w.health_timeout_secs != 0
                || !w.spec.health_path.is_empty()
                || !w.spec.health_exec.is_empty())
        {
            return Err("cannot mix health phases and legacy health_* fields".into());
        }
        for (name, probe) in [
            ("startup", &self.startup),
            ("readiness", &self.readiness),
            ("liveness", &self.liveness),
        ] {
            if let Some(p) = probe {
                p.validate(&w.spec).map_err(|e| format!("{name}: {e}"))?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Registry(Mutex<BTreeMap<String, Monitor>>);

impl Registry {
    pub(super) fn reset(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }

    pub(super) fn needs_recovery(&self, id: &str, health: &Health) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|m| m.health == *health && m.failed)
    }

    pub(super) fn inspect(
        &self,
        driver: &Driver,
        id: &str,
        workload: &Workload,
        address: &str,
        deadline: Option<Instant>,
    ) -> Option<DriverResponse> {
        // Each instance is serialized by driver_locks. Never hold the global
        // map lock while a blocking TCP, HTTP or exec check is in flight.
        let now = Instant::now();
        let mut state = self
            .0
            .lock()
            .unwrap()
            .remove(id)
            .filter(|m| m.health == workload.health)
            .unwrap_or_else(|| Monitor::new(&workload.health, now));
        let status = state.observe(now, |p| {
            let timeout = deadline.map_or(p.timeout(), |d| {
                p.timeout().min(d.saturating_duration_since(Instant::now()))
            });
            if timeout.is_zero() {
                return Err("rollout deadline exceeded".into());
            }
            driver.probe(id, &p.spec(&workload.spec), address, p.port, timeout)
        });
        self.0.lock().unwrap().insert(id.into(), state);
        status.response()
    }
}

impl Status {
    fn response(self) -> Option<DriverResponse> {
        let mut response = DriverResponse::default();
        match self {
            Self::Ready => return None,
            Self::Waiting(reason) => response.not_ready = Some(reason),
            Self::Failed(reason) => response.unhealthy = Some(reason),
        }
        Some(response)
    }
}
