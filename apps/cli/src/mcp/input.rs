//! Strict MCP schemas. No user-supplied URLs, working directories, shell
//! templates, environment variables or output destinations.
use anyhow::{Result, ensure};
use orch_model::Submit;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Pool {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Id {
    /// The 48 hexadecimal characters returned by the controller.
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Workspace {
    pub name: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    /// Last ID or workspace name from the preceding page.
    pub after: Option<String>,
    /// Maximum rows. Default 10, maximum 20.
    #[serde(default = "page_size")]
    #[schemars(range(min = 1, max = 20))]
    pub limit: usize,
}

fn page_size() -> usize {
    10
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Logs {
    pub id: String,
    /// Zero-based line number.
    #[serde(default)]
    pub offset: usize,
    /// Maximum lines. Default 100, maximum 256.
    #[serde(default = "lines")]
    #[schemars(range(min = 1, max = 256))]
    pub limit: usize,
}

fn lines() -> usize {
    100
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(super) struct Task {
    /// Executable and arguments, passed separately to the remote sandbox.
    #[schemars(length(min = 1, max = 1024))]
    argv: Vec<String>,
    /// Target OS: linux, darwin, windows.
    os: Option<String>,
    /// Target architecture: arm64 or amd64.
    arch: Option<String>,
    /// Required worker labels, for example ["rust"].
    #[serde(default)]
    toolchains: Vec<String>,
    #[serde(default = "cpu")]
    #[schemars(range(min = 1))]
    cpu: u32,
    #[serde(default = "memory")]
    #[schemars(range(min = 1))]
    memory_mb: u64,
    #[serde(default = "timeout")]
    #[schemars(range(min = 1, max = 86400))]
    timeout_secs: u64,
    /// Relative output paths inside the remote workspace.
    #[serde(default)]
    artifacts: Vec<String>,
}

fn cpu() -> u32 {
    1
}
fn memory() -> u64 {
    512
}
fn timeout() -> u64 {
    600
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Run {
    /// Idempotency key for retrying this exact submission.
    pub key: Option<String>,
    #[serde(flatten)]
    pub task: Task,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedRun {
    pub name: String,
    /// Exact content ID from orch_workspace.
    pub revision: String,
    pub key: Option<String>,
    #[serde(flatten)]
    pub task: Task,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Member {
    /// Name unique in the group.
    pub name: String,
    #[serde(flatten)]
    task: Task,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Group {
    pub key: Option<String>,
    #[schemars(length(min = 1, max = 64))]
    pub tasks: Vec<Member>,
}

pub(super) fn key(key: Option<String>) -> Result<String> {
    let key = key.unwrap_or_else(|| Uuid::new_v4().to_string());
    ensure!(
        !key.trim().is_empty() && key.len() <= 160 && !key.chars().any(char::is_control),
        "invalid submission key"
    );
    Ok(key)
}

pub(super) fn id(raw: &str) -> Result<()> {
    ensure!(
        raw.len() == 48 && raw.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected a 48-digit hexadecimal ID"
    );
    Ok(())
}

pub(super) fn name(raw: &str) -> Result<()> {
    ensure!(
        raw.len() <= 128
            && raw
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
        "invalid workspace or task name"
    );
    Ok(())
}

impl Task {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.argv.first().is_some_and(|v| !v.trim().is_empty())
                && self.argv.len() <= 1024
                && self.argv.iter().map(String::len).sum::<usize>() <= 65536
                && !self.argv.iter().any(|v| v.contains('\0')),
            "invalid argv"
        );
        ensure!(
            self.cpu > 0 && self.memory_mb > 0 && (1..=86400).contains(&self.timeout_secs),
            "positive CPU and memory and a 1..86400 second timeout are required"
        );
        ensure!(
            matches!(
                self.os.as_deref(),
                None | Some("linux" | "darwin" | "windows")
            ) && matches!(self.arch.as_deref(), None | Some("amd64" | "arm64")),
            "unsupported target OS or architecture"
        );
        ensure!(
            self.toolchains.len() <= 64
                && self
                    .toolchains
                    .iter()
                    .all(|s| !s.trim().is_empty() && s.len() <= 128),
            "invalid toolchain list"
        );
        ensure!(
            self.artifacts.len() <= 64
                && self.artifacts.iter().all(|s| s.len() <= 1024
                    && !s.contains(['\\', ':'])
                    && !s.chars().any(char::is_control)
                    && !s.split('/').any(|p| matches!(p, "" | "." | ".."))),
            "artifacts must be relative workspace paths"
        );
        Ok(())
    }

    pub fn request<S>(self, key: String, snapshot: S) -> Submit<S> {
        Submit {
            snapshot,
            key,
            argv: self.argv,
            os: self.os,
            arch: self.arch,
            toolchains: self.toolchains,
            cpu: self.cpu,
            memory_mb: self.memory_mb,
            timeout_secs: self.timeout_secs,
            artifacts: self.artifacts,
        }
    }
}

impl Group {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.tasks.len()),
            "a group requires 1 to 64 tasks"
        );
        let mut seen = HashSet::new();
        for member in &self.tasks {
            name(&member.name)?;
            ensure!(seen.insert(&member.name), "duplicate task name");
            member.task.validate()?;
        }
        ensure!(
            serde_json::to_vec(&self.tasks)?.len() <= 1024 * 1024,
            "group definitions exceed 1 MiB"
        );
        Ok(())
    }
}
