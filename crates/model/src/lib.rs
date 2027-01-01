pub use orch_workspace::Snapshot;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submit<S = Snapshot> {
    pub snapshot: S,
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

impl<S> Submit<S> {
    /// Separate the request metadata from the snapshot without cloning its file data.
    pub fn with_snapshot<T>(&self, snapshot: T) -> Submit<T> {
        Submit {
            snapshot,
            argv: self.argv.clone(),
            os: self.os.clone(),
            arch: self.arch.clone(),
            toolchains: self.toolchains.clone(),
            cpu: self.cpu,
            memory_mb: self.memory_mb,
            timeout_secs: self.timeout_secs,
            artifacts: self.artifacts.clone(),
            key: self.key.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Reserved,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Unknown,
}
impl Status {
    pub fn terminal(&self) -> bool {
        !matches!(self, Self::Running | Self::Reserved | Self::Queued)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub snapshot_id: String,
    pub snapshot_bytes: usize,
    pub argv: Vec<String>,
    pub status: Status,
    pub node: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    pub cancel_requested: bool,
    pub cpu: u32,
    pub memory_mb: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct Poll {
    #[serde(flatten)]
    pub node: Node,
    pub session: String,
    #[serde(default)]
    pub concurrency: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease<S = Snapshot> {
    pub id: String,
    pub attempt: String,
    pub submit: Submit<S>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeltaPoll {
    pub poll: Poll,
    pub cached: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<HostLoad>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostLoad {
    pub cpu_percent: f32,
    pub memory_total_mb: u64,
    pub memory_used_mb: u64,
}

pub const MAX_ADVERTISED_BLOBS: usize = 512;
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
