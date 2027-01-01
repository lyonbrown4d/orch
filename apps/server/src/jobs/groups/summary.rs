use orch_model::{Job, Status};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

/// Do not depend on worker completion order. Once all members have a result,
/// use the first failure in the submitted plan unless any outcome is unknown.
pub(super) fn outcome(jobs: &[Job]) -> (Outcome, Option<i32>) {
    if jobs.iter().all(|j| j.status == Status::Queued) {
        return (Outcome::Pending, None);
    }
    if jobs.iter().any(|j| !j.status.terminal()) {
        return (Outcome::Running, None);
    }
    if jobs.iter().any(|j| j.status == Status::Unknown) {
        return (Outcome::Unknown, Some(125));
    }
    for job in jobs {
        match job.status {
            Status::Failed => {
                return (
                    Outcome::Failed,
                    Some(job.exit_code.filter(|v| *v != 0).unwrap_or(1)),
                );
            }
            Status::TimedOut => return (Outcome::Failed, Some(124)),
            _ => {}
        }
    }
    if jobs.iter().any(|j| j.status == Status::Cancelled) {
        return (Outcome::Cancelled, Some(130));
    }
    (Outcome::Succeeded, Some(0))
}
