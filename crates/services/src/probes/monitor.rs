//! Worker-local counters for one instance generation. A missed interval never
//! counts as a failed check, even if a worker was unreachable for many periods.
use super::{Duration, Health, Instant, Probe};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Status {
    Ready,
    Waiting(String),
    Failed(String),
}

#[derive(Default)]
struct Sample {
    next: Option<Instant>,
    successes: bool,
    consecutive_failures: u32,
    reason: Option<String>,
}

impl Sample {
    fn check(
        &mut self,
        probe: &Probe,
        origin: Instant,
        now: Instant,
        attempt: &mut impl FnMut(&Probe) -> Result<(), String>,
    ) {
        let next = self
            .next
            .unwrap_or_else(|| origin + Duration::from_millis(probe.start_period_ms));
        if now < next {
            return;
        }
        let interval = match probe.interval_ms {
            0 => Duration::from_secs(1),
            ms => Duration::from_millis(ms),
        };
        self.next = Some(now + interval);
        match attempt(probe) {
            Ok(()) => {
                self.successes = true;
                self.consecutive_failures = 0;
                self.reason = None;
            }
            Err(reason) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.reason = Some(reason);
            }
        }
    }

    fn reached(&self, probe: &Probe, default: u32) -> bool {
        self.consecutive_failures
            >= if probe.retries == 0 {
                default
            } else {
                probe.retries
            }
    }

    fn detail(&self, phase: &str) -> String {
        match &self.reason {
            None => format!("{phase}: waiting for start period"),
            Some(reason) => format!(
                "{phase}: {} consecutive failures: {reason}",
                self.consecutive_failures
            ),
        }
    }
}

pub(super) struct Monitor {
    pub(super) health: Health,
    pub(super) failed: bool,
    launch: Instant,
    started: Option<Instant>,
    startup: Sample,
    readiness: Sample,
    liveness: Sample,
}

impl Monitor {
    pub(super) fn new(health: &Health, launch: Instant) -> Self {
        Self {
            health: health.clone(),
            failed: false,
            launch,
            started: None,
            startup: Sample::default(),
            readiness: Sample::default(),
            liveness: Sample::default(),
        }
    }

    pub(super) fn observe(
        &mut self,
        now: Instant,
        mut attempt: impl FnMut(&Probe) -> Result<(), String>,
    ) -> Status {
        self.failed = false;
        if self.started.is_none()
            && let Some(p) = &self.health.startup
        {
            self.startup.check(p, self.launch, now, &mut attempt);
            if !self.startup.successes {
                let reason = self.startup.detail("startup");
                if self.startup.reached(p, 30) {
                    self.failed = true;
                    return Status::Failed(reason);
                }
                return Status::Waiting(reason);
            }
        }
        let started = *self.started.get_or_insert(now);
        // Always check liveness even while this instance is out of rotation.
        if let Some(p) = &self.health.liveness {
            self.liveness.check(p, started, now, &mut attempt);
            if self.liveness.reached(p, 30) {
                self.failed = true;
                return Status::Failed(self.liveness.detail("liveness"));
            }
        }
        if let Some(p) = &self.health.readiness {
            self.readiness.check(p, started, now, &mut attempt);
            if !self.readiness.successes || self.readiness.reached(p, 1) {
                return Status::Waiting(self.readiness.detail("readiness"));
            }
        }
        Status::Ready
    }
}
