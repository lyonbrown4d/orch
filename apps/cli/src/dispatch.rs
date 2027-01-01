use crate::{
    api::{Api, Role, send},
    commands::{Action, Cli, Command, Compose, Gossip, Raft, Resource, Scope, Stack},
    jobs, monitor, namespace, print_json,
};
use anyhow::{Result, ensure};
use reqwest::Method;
use serde_json::{Value, json};

fn service(api: &Api, action: Action) -> Result<Value> {
    let (Scope { name, workload }, verb, target) = match action {
        Action::Status { name } => return api.get(&["apps", &name]),
        Action::Start(scope) => (scope, "start", None),
        Action::Stop(scope) => (scope, "stop", None),
        Action::Restart(scope) => (scope, "restart", None),
        Action::Delete { name } => (
            Scope {
                name,
                workload: Vec::new(),
            },
            "delete",
            None,
        ),
        Action::Rollback { name } => (
            Scope {
                name,
                workload: Vec::new(),
            },
            "rollback",
            None,
        ),
        Action::Migrate { scope, to } => (scope, "migrate", Some(to)),
        Action::Failover { scope, to } => (scope, "failover", to),
        Action::Rebalance(scope) => (scope, "rebalance", None),
    };
    let mut body = target.map_or_else(|| json!({}), |t| json!({"target":t}));
    if !workload.is_empty() {
        body["workloads"] = json!(workload);
    }
    let request = api.request(Method::POST, &["apps", &name, verb])?;
    send(request.json(&body))
}

pub(crate) fn execute(cli: Cli) -> Result<i32> {
    let json = cli.json;
    let namespace = namespace::Namespace::new(cli.namespace)?;
    let command = match cli.command {
        Command::Worker(cmd) => {
            return crate::worker::run(cmd, cli.server.as_deref(), cli.allow_http, json);
        }
        Command::HostDns(command) => {
            command.run_with_json(json)?;
            return Ok(0);
        }
        Command::Parse(input) | Command::Compose(Compose::Import(input)) => {
            print_json(&namespace.validate(input.load()?)?)?;
            return Ok(0);
        }
        Command::Validate(input) => {
            namespace.validate(input.load()?)?;
            print_json(&json!({"valid":true}))?;
            return Ok(0);
        }
        other => other,
    };
    let role = match &command {
        Command::Ready(_) | Command::Health => Role::Public,
        Command::Watch(watch) => watch.role(),
        Command::Run(_)
        | Command::Group(_)
        | Command::Pool(_)
        | Command::Mcp(_)
        | Command::Workspace(_)
        | Command::Wait { .. }
        | Command::Cancel { .. }
        | Command::Artifacts { .. }
        | Command::Logs { workload: None, .. }
        | Command::Jobs(_)
        | Command::Nodes
        | Command::Diagnostics
        | Command::Runtimes
        | Command::Describe(monitor::Describe::Node { .. })
        | Command::Get(
            Resource::Job { .. } | Resource::Jobs(_) | Resource::Nodes | Resource::Runtimes,
        ) => Role::Compute,
        _ => Role::Admin,
    };
    let server = cli.server.as_deref().unwrap_or("http://127.0.0.1:17443");
    let api = Api::new(server, cli.allow_http, role, namespace)?;
    let response: Value = match command {
        Command::Storage(cmd) => cmd.execute(&api)?,
        Command::Volume(cmd) => cmd.execute(&api)?,
        Command::Workspace(cmd) => return crate::workspaces::execute(&api, cmd, json),
        Command::Group(cmd) => return crate::groups::execute(&api, cmd, json),
        Command::Pool(options) => return crate::pool::execute(&api, options, json),
        Command::Mcp(options) => return crate::mcp::execute(api, options),
        Command::Run(args) => return jobs::run(&api, args, json),
        Command::Wait { id } => return jobs::wait(&api, api.get(&["jobs", &id])?, None, json),
        Command::ConfirmStopped {
            id,
            node,
            reason,
            confirmed,
        } => send(
            api.request(
                Method::POST,
                &["maintenance", "jobs", &id, "confirm-stopped"],
            )?
            .json(&json!({"node":node, "reason":reason, "confirmed":confirmed})),
        )?,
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
        Command::Raft(Raft::AddVoter {
            id,
            address,
            api_url,
            authorize_only,
        }) => {
            let mut request = json!({"id":id,"authorize_only":authorize_only});
            if let Some(address) = address {
                request["address"] = json!(address);
            }
            if let Some(url) = api_url {
                request["api_url"] = json!(url);
            }
            send(
                api.request(Method::POST, &["raft", "add-voter"])?
                    .json(&request),
            )?
        }
        Command::Raft(Raft::RemoveVoter { id }) => send(
            api.request(Method::POST, &["raft", "remove-voter"])?
                .json(&json!({"id":id})),
        )?,
        Command::Jobs(page) | Command::Get(Resource::Jobs(page)) => {
            jobs::list(&api, json, page)?;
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
        Command::Parse(_)
        | Command::Compose(_)
        | Command::Validate(_)
        | Command::HostDns(_)
        | Command::Worker(_) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_health_requires_positive_signal() {
        assert_eq!(health_code(&json!({"healthy":true})), 0);
        assert_eq!(health_code(&json!({"healthy":false})), 1);
        assert_eq!(health_code(&json!({"ok":true})), 1);
    }
}
