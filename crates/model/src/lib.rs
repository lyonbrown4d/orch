pub use orch_workspace::Snapshot;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submit {
    pub snapshot: Snapshot,
    pub argv: Vec<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    #[serde(default)]
    pub toolchains: Vec<String>,
    pub cpu: u32,
    pub memory_mb: u64,
    pub timeout_secs: u64,
    #[serde(default)]
    pub artifacts: Vec<String>,
    pub key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Unknown,
}
impl Status {
    pub fn terminal(&self) -> bool {
        !matches!(self, Self::Running | Self::Queued)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub snapshot_id: String,
    pub argv: Vec<String>,
    pub status: Status,
    pub node: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub created_ms: u64,
    pub finished_ms: Option<u64>,
    pub cancel_requested: bool,
    pub cpu: u32,
    pub memory_mb: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub os: String,
    pub arch: String,
    pub cpu: u32,
    pub memory_mb: u64,
    pub sandbox: bool,
    pub reason: Option<String>,
    pub toolchains: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub attempt: String,
    pub submit: Submit,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Heartbeat {
    pub id: String,
    pub attempt: String,
    pub logs: Vec<String>,
    pub offset: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ack {
    pub cancel: bool,
    pub offset: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finish {
    pub id: String,
    pub attempt: String,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub timed_out: bool,
    pub artifacts: Option<Snapshot>,
}
