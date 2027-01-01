mod api;
mod jobs;
mod monitor;
mod namespace;

use anyhow::{Result, ensure};
use api::{Api, Role, send};
use clap::{Args, Parser, Subcommand};
use orch_model::Job;
use reqwest::Method;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "orch",
    version,
    about = "Run distributed jobs and manage services",
    after_help = "Set ORCH_TOKEN for compute and ORCH_ADMIN_TOKEN for administration. ORCH_CA_FILE accepts a PEM bundle for a private CA. Use 'orch run -- PROGRAM [ARGS]...' to verify the current workspace."
)]
struct Cli {
    /// Control plane origin or full API base URL.
    #[arg(
        long,
        env = "ORCH_SERVER",
        default_value = "http://127.0.0.1:17443",
        global = true
    )]
    server: String,

    /// Group services as APP.NAMESPACE and named volumes as NAMESPACE.VOLUME.
    #[arg(short = 'n', long, env = "ORCH_NAMESPACE", global = true)]
    namespace: Option<String>,

    /// Allow cleartext credentials on a trusted non-local test network.
    #[arg(long, global = true)]
    allow_http: bool,

    /// Emit one JSON response on stdout. Suppresses live logs during run and wait.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Submit an immutable snapshot, and stream logs unless detached.
    #[command(after_help = "Example: orch run --os linux --memory 2Gi -- go test ./...")]
    Run(jobs::Run),
    /// List compute jobs.
    Jobs,
    /// List execution nodes and capabilities.
    Nodes,
    /// Wait for a job and return its exit code. Ctrl+C detaches.
    Wait { id: String },
    /// Wait for a service state, reporting degraded workloads.
    WaitApp(monitor::WaitApp),
    /// Inspect an app, an active compute node or a workload.
    #[command(subcommand)]
    Describe(monitor::Describe),
    /// List recent events.
    Events,
    /// Poll resources and print one JSON snapshot per line.
    Watch(monitor::Watch),
    /// Check cluster health and report degraded services.
    Health,
    /// Inspect the control plane host.
    Hostinfo,
    /// Import a supported Compose file to the orch data model.
    #[command(subcommand)]
    Compose(Compose),
    /// Request cancellation.
    Cancel { id: String },
    /// Read job output or the last lines of an app workload.
    Logs {
        /// Job ID, or app name with --workload.
        id: String,
        #[arg(long, conflicts_with = "offset")]
        workload: Option<String>,
        #[arg(long, default_value_t = 100)]
        tail: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Verify and extract job outputs into a new directory.
    Artifacts {
        id: String,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Inspect server runtime and scheduling diagnostics.
    Diagnostics,
    /// Check whether the control plane is ready.
    Ready(monitor::Ready),
    /// Show the available service runtimes.
    Runtimes,
    /// Inspect or change the cluster membership.
    #[command(subcommand)]
    Raft(Raft),
    /// Inspect discovered peers.
    #[command(subcommand)]
    Gossip(Gossip),
    /// Inspect a resource or list.
    #[command(subcommand)]
    Get(Resource),
    /// Manage DNS settings on this machine.
    HostDns(orch_hostdns::HostDns),
    /// Print the normalized manifest locally, including configured environment values.
    #[command(alias = "render")]
    Parse(FileInput),
    /// Validate a manifest locally without contacting the control plane.
    Validate(FileInput),
    /// Deploy a YAML, JSON, .orch or Compose manifest.
    Apply(FileInput),
    /// Manage a service stack.
    #[command(subcommand)]
    Stack(Stack),
    #[command(flatten)]
    App(Action),
}

#[derive(Subcommand)]
enum Compose {
    Import(FileInput),
}

#[derive(Subcommand)]
enum Raft {
    Status,
    Members,
    AddVoter { id: u64 },
    RemoveVoter { id: u64 },
}

#[derive(Subcommand)]
enum Gossip {
    Members,
}

#[derive(Subcommand)]
enum Stack {
    #[command(alias = "update")]
    Apply(FileInput),
    List,
    History {
        name: String,
    },
    #[command(flatten)]
    Action(Action),
}

#[derive(Args)]
struct FileInput {
    #[arg(short, long)]
    file: PathBuf,
    /// Supply a non-secret manifest variable. Repeat for multiple variables.
    #[arg(long = "var", value_name = "NAME=VALUE")]
    variables: Vec<String>,
}

impl FileInput {
    fn load(self) -> Result<orch_manifest::App> {
        let mut vars = std::collections::BTreeMap::new();
        for item in self.variables {
            let (key, value) = item
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--var requires NAME=VALUE"))?;
            ensure!(
                key.as_bytes()
                    .first()
                    .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
                    && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                "invalid --var name"
            );
            ensure!(
                vars.insert(key.to_owned(), value.to_owned()).is_none(),
                "duplicate --var name {key}"
            );
        }
        orch_manifest::load_with(&self.file, &vars).map_err(anyhow::Error::msg)
    }
}

#[derive(Subcommand)]
enum Resource {
    ServiceNodes,
    Jobs,
    Job { id: String },
    Nodes,
    Apps,
    App { name: String },
    Workloads,
    Volumes,
    Assignments,
    Runtimes,
    Revisions { name: String },
    Workload { app: String, workload: String },
    Routes,
}

#[derive(Args)]
struct Scope {
    name: String,
    /// Limit the operation to one workload in this app.
    #[arg(long)]
    workload: Option<String>,
}

#[derive(Subcommand)]
enum Action {
    /// Show the state of an app.
    Status {
        name: String,
    },
    Start(Scope),
    Stop(Scope),
    Restart(Scope),
    Delete {
        name: String,
    },
    Rollback {
        name: String,
    },
    Migrate {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        to: String,
    },
    Failover {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        to: Option<String>,
    },
    Rebalance(Scope),
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn service(api: &Api, action: Action) -> Result<Value> {
    let (Scope { name, workload }, verb, target) = match action {
        Action::Status { name } => return api.get(&["apps", &name]),
        Action::Start(scope) => (scope, "start", None),
        Action::Stop(scope) => (scope, "stop", None),
        Action::Restart(scope) => (scope, "restart", None),
        Action::Delete { name } => (
            Scope {
                name,
                workload: None,
            },
            "delete",
            None,
        ),
        Action::Rollback { name } => (
            Scope {
                name,
                workload: None,
            },
            "rollback",
            None,
        ),
        Action::Migrate { scope, to } => (scope, "migrate", Some(to)),
        Action::Failover { scope, to } => (scope, "failover", to),
        Action::Rebalance(scope) => (scope, "rebalance", None),
    };
    let body = target.map_or_else(|| json!({}), |t| json!({"target":t}));
    let request = match workload {
        Some(workload) => api.request(Method::POST, &["workloads", &name, &workload, verb])?,
        None => api.request(Method::POST, &["apps", &name, verb])?,
    };
    send(request.json(&body))
}

fn list_jobs(api: &Api, json: bool) -> Result<()> {
    let jobs: Vec<Job> = api.get(&["jobs"])?;
    if json {
        return print_json(&jobs);
    }
    println!("ID\tSTATUS\tNODE\tEXIT\tSNAPSHOT");
    for job in jobs {
        println!(
            "{}\t{:?}\t{}\t{}\t{}",
            job.id,
            job.status,
            job.node.as_deref().unwrap_or("-"),
            job.exit_code
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            job.snapshot_id
        );
    }
    Ok(())
}

fn execute(cli: Cli) -> Result<i32> {
    let json = cli.json;
    let namespace = namespace::Namespace::new(cli.namespace)?;
    let command = match cli.command {
        Command::HostDns(command) => {
            command.run_with_json(json)?;
            return Ok(0);
        }
        Command::Parse(input) | Command::Compose(Compose::Import(input)) => {
            print_json(&namespace.qualify(input.load()?)?)?;
            return Ok(0);
        }
        Command::Validate(input) => {
            namespace.qualify(input.load()?)?;
            print_json(&json!({"valid":true}))?;
            return Ok(0);
        }
        other => other,
    };
    let role = match &command {
        Command::Ready(_) | Command::Health => Role::Public,
        Command::Watch(watch) => watch.role(),
        Command::Run(_)
        | Command::Wait { .. }
        | Command::Cancel { .. }
        | Command::Artifacts { .. }
        | Command::Logs { workload: None, .. }
        | Command::Jobs
        | Command::Nodes
        | Command::Diagnostics
        | Command::Runtimes
        | Command::Describe(monitor::Describe::Node { .. })
        | Command::Get(
            Resource::Job { .. } | Resource::Jobs | Resource::Nodes | Resource::Runtimes,
        ) => Role::Compute,
        _ => Role::Admin,
    };
    let api = Api::new(&cli.server, cli.allow_http, role, namespace)?;
    let response: Value = match command {
        Command::Run(args) => return jobs::run(&api, args, json),
        Command::Wait { id } => return jobs::wait(&api, api.get(&["jobs", &id])?, None, json),
        Command::Cancel { id } => {
            print_json(&jobs::cancel(&api, &id)?)?;
            return Ok(0);
        }
        Command::Logs {
            id,
            workload,
            tail,
            offset,
        } => {
            let Some(workload) = workload else {
                jobs::logs(&api, &id, offset, json)?;
                return Ok(0);
            };
            ensure!(tail > 0, "tail must be positive");
            let view: Value = send(
                api.request(Method::GET, &["apps", &id, "logs"])?
                    .query(&[("workload", workload), ("tail", tail.to_string())]),
            )?;
            if !json && let Some(text) = view.get("logs").and_then(Value::as_str) {
                print!("{text}");
                return Ok(0);
            }
            view
        }
        Command::Artifacts { id, output } => {
            jobs::artifacts(&api, &id, output, json)?;
            return Ok(0);
        }
        Command::Diagnostics => api.get(&["diagnostics"])?,
        Command::Ready(check) => check.get(&api)?,
        Command::WaitApp(wait) => return print_json(&wait.get(&api)?).map(|_| 0),
        Command::Health => {
            let health: Value = api.get(&["health"])?;
            print_json(&health)?;
            return Ok(health_code(&health));
        }
        Command::Hostinfo => api.get(&["hostinfo"])?,
        Command::Events => api.list("events")?,
        Command::Watch(watch) => return watch.run(&api),
        Command::Describe(resource) => resource.get(&api)?,
        Command::Runtimes | Command::Get(Resource::Runtimes) => api.get(&["runtimes"])?,
        Command::Gossip(Gossip::Members) => api.get(&["gossip", "members"])?,
        Command::Raft(Raft::Status) => api.get(&["raft", "status"])?,
        Command::Raft(Raft::Members) => api.get(&["raft", "members"])?,
        Command::Raft(Raft::AddVoter { id }) => send(
            api.request(Method::POST, &["raft", "add-voter"])?
                .json(&json!({"id":id})),
        )?,
        Command::Raft(Raft::RemoveVoter { id }) => send(
            api.request(Method::POST, &["raft", "remove-voter"])?
                .json(&json!({"id":id})),
        )?,
        Command::Jobs | Command::Get(Resource::Jobs) => {
            list_jobs(&api, json)?;
            return Ok(0);
        }
        Command::Nodes | Command::Get(Resource::Nodes) => api.get(&["nodes"])?,
        Command::Get(Resource::Job { id }) => api.get(&["jobs", &id])?,
        Command::Get(Resource::Apps) | Command::Stack(Stack::List) => api.list("apps")?,
        Command::Get(Resource::App { name }) => api.get(&["apps", &name])?,
        Command::Get(Resource::Workloads) => api.list("workloads")?,
        Command::Get(Resource::Volumes) => api.list("volumes")?,
        Command::Get(Resource::Assignments) => api.list("assignments")?,
        Command::Get(Resource::Revisions { name }) | Command::Stack(Stack::History { name }) => {
            api.get(&["apps", &name, "revisions"])?
        }
        Command::Get(Resource::Workload { app, workload }) => {
            api.get(&["workloads", &app, &workload, "status"])?
        }
        Command::Get(Resource::Routes) => api.list("routes")?,
        Command::Get(Resource::ServiceNodes) => api.get(&["service-nodes"])?,
        Command::Apply(input) | Command::Stack(Stack::Apply(input)) => api.apply(input.load()?)?,
        Command::Stack(Stack::Action(action)) | Command::App(action) => service(&api, action)?,
        Command::Parse(_) | Command::Compose(_) | Command::Validate(_) | Command::HostDns(_) => {
            unreachable!()
        }
    };
    print_json(&response)?;
    // Persisting desired state can succeed even when service startup failed.
    // Keep the full view on stdout and propagate failure to automation.
    Ok(i32::from(
        response.get("state").and_then(Value::as_str) == Some("degraded")
            || response.get("ready").and_then(Value::as_bool) == Some(false),
    ))
}

fn health_code(health: &Value) -> i32 {
    i32::from(health["healthy"] != true)
}

fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    let code = execute(cli).unwrap_or_else(|e| {
        if json {
            eprintln!("{}", json!({"error":format!("{e:#}")}));
        } else {
            eprintln!("orch: {e:#}");
        }
        125
    });
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cluster_health_requires_positive_signal() {
        assert_eq!(health_code(&json!({"healthy":true})), 0);
        assert_eq!(health_code(&json!({"healthy":false})), 1);
        assert_eq!(health_code(&json!({"ok":true})), 1);
    }

    #[test]
    fn namespace_is_global() {
        for args in [
            "orch --namespace qa stack list",
            "orch describe workload pg --app db -n qa",
            "orch stack restart db --workload pg --namespace qa",
        ] {
            let cli = Cli::try_parse_from(args.split_whitespace()).unwrap();
            assert_eq!(cli.namespace.as_deref(), Some("qa"));
        }
    }

    #[test]
    fn check_command_structure() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_monitor_commands() {
        for args in [
            "orch wait-app db --for running --timeout 2m",
            "orch ready --wait --timeout 10s",
            "orch stack history db",
            "orch watch apps --count 2",
            "orch describe workload pg --app db",
            "orch compose import -f compose.yaml",
        ] {
            Cli::try_parse_from(args.split_whitespace()).unwrap();
        }
    }

    #[test]
    fn preserve_flags_after_double_dash() {
        let cli = Cli::try_parse_from([
            "orch",
            "run",
            "--workspace",
            ".",
            "--",
            "cargo",
            "test",
            "--json",
        ])
        .unwrap();
        assert!(!cli.json);
        assert!(matches!(cli.command, Command::Run(_)));
    }

    #[test]
    fn scoped_operations_preserve_workload_and_target() {
        for verb in ["start", "stop", "restart", "rebalance", "failover"] {
            Cli::try_parse_from(["orch", verb, "db", "--workload", "pg"]).unwrap();
        }
        let cli = Cli::try_parse_from([
            "orch",
            "stack",
            "migrate",
            "db",
            "--workload",
            "pg",
            "--to",
            "node-b",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Command::Stack(Stack::Action(Action::Migrate { scope, to }))
            if scope.name == "db" && scope.workload.as_deref() == Some("pg") && to == "node-b")
        );
        for verb in ["delete", "rollback"] {
            assert!(Cli::try_parse_from(["orch", verb, "db", "--workload", "pg"]).is_err());
        }
    }

    #[test]
    fn action_requires_target_for_migration() {
        assert!(Cli::try_parse_from(["orch", "migrate", "db"]).is_err());
        assert!(Cli::try_parse_from(["orch", "stack", "migrate", "db", "--to", "node-b"]).is_ok());
    }
}
