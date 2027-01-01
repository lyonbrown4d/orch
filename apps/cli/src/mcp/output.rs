//! Keep MCP payloads bounded even when the API has a full job history.
use super::input::{self, Id, Logs, Page};
use crate::api::{Api, send};
use anyhow::{Context, Result, ensure};
use reqwest::Method;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

const MAX_BYTES: usize = 64 * 1024;

pub(super) fn error(message: &str) -> CallToolResult {
    let end = message.floor_char_boundary(2048);
    CallToolResult::structured_error(json!({"error":&message[..end]}))
}

pub(super) fn bounded(value: Value) -> Result<Value> {
    ensure!(value.is_object(), "expected a compute response object");
    ensure!(
        serde_json::to_vec(&value)?.len() <= MAX_BYTES,
        "tool output exceeded 64 KiB"
    );
    Ok(value)
}

pub(super) fn job(mut value: Value) -> Result<Value> {
    let object = value.as_object_mut().context("invalid job response")?;
    ensure!(
        object.get("id").is_some_and(Value::is_string)
            && object.get("status").is_some_and(Value::is_string),
        "missing job ID or status"
    );
    // argv may contain credentials. A model observing a previous job only
    // needs its ID, outcome, snapshot, allocation and timing.
    object.remove("argv");
    if let Some(Value::String(reason)) = object.get_mut("error")
        && reason.len() > 1024
    {
        reason.truncate(reason.floor_char_boundary(1024));
        object.insert("error_truncated".into(), true.into());
    }
    Ok(value)
}

pub(super) fn group(mut value: Value) -> Result<Value> {
    ensure!(
        value["id"].is_string() && value["status"].is_string(),
        "invalid group response"
    );
    let tasks = value
        .get_mut("tasks")
        .and_then(Value::as_array_mut)
        .context("missing group tasks")?;
    ensure!((1..=64).contains(&tasks.len()), "invalid group size");
    for task in tasks {
        let job = task.get_mut("job").context("missing group job")?;
        ensure!(
            job["id"].is_string() && job["status"].is_string(),
            "invalid group member"
        );
        *job = json!({
            "id":job["id"],"status":job["status"],"exit_code":job["exit_code"],
            "cancel_requested":job["cancel_requested"],"snapshot_id":job["snapshot_id"]
        });
    }
    Ok(value)
}

pub(super) fn record(api: &Api, resource: &str, request: Id, cancel: bool) -> Result<Value> {
    input::id(&request.id)?;
    let value: Value = if cancel {
        send(api.request(Method::POST, &[resource, &request.id, "cancel"])?)?
    } else {
        api.get(&[resource, &request.id])?
    };
    ensure!(
        value["id"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(&request.id)),
        "unexpected response ID"
    );
    if resource == "groups" {
        group(value)
    } else {
        job(value)
    }
}

pub(super) fn page(api: &Api, resource: &str, page: Page) -> Result<Value> {
    ensure!((1..=20).contains(&page.limit), "page limit must be 1..20");
    if let Some(after) = &page.after {
        if resource == "workspaces" {
            input::name(after)?;
        } else {
            input::id(after)?;
        }
    }
    let rows: Vec<Value> = send(api.request(Method::GET, &[resource])?.query(&page))?;
    ensure!(rows.len() <= page.limit, "unexpected compute page size");
    let mut items = Vec::new();
    for mut row in rows {
        match resource {
            "groups" => {
                let count = row["tasks"].as_array().context("invalid group page")?.len();
                let obj = row.as_object_mut().context("invalid group")?;
                obj.remove("tasks");
                obj.insert("task_count".into(), count.into());
            }
            "jobs" => row = job(row)?,
            _ => {}
        }
        items.push(row);
    }
    let field = if resource == "workspaces" {
        "name"
    } else {
        "id"
    };
    let next = if items.len() == page.limit {
        items.last().and_then(|row| row[field].as_str())
    } else {
        None
    };
    Ok(json!({"items":items,"next_after":next}))
}

pub(super) fn pool(api: &Api) -> Result<Value> {
    let mut value: Value = api.get(&["pool"])?;
    let workers = value
        .get_mut("workers")
        .and_then(Value::as_array_mut)
        .context("invalid pool response")?;
    let count = workers.len();
    let mut budget = MAX_BYTES - 4096;
    let mut keep = 0;
    for worker in workers.iter() {
        let bytes = serde_json::to_vec(worker)?.len() + 1;
        if bytes > budget || keep == 64 {
            break;
        }
        keep += 1;
        budget -= bytes;
    }
    workers.truncate(keep);
    value["omitted_workers"] = (count - keep).into();
    Ok(value)
}

pub(super) fn logs(api: &Api, request: Logs) -> Result<Value> {
    input::id(&request.id)?;
    ensure!(
        (1..=256).contains(&request.limit),
        "line limit must be 1..256"
    );
    let rows: Vec<String> = send(
        api.request(Method::GET, &["jobs", &request.id, "logs"])?
            .query(&[("offset", request.offset)]),
    )?;
    lines(rows, request.offset, request.limit)
}

pub(super) fn lines(rows: Vec<String>, offset: usize, limit: usize) -> Result<Value> {
    let count = rows.len();
    let mut lines = Vec::new();
    let mut budget = MAX_BYTES - 4096;
    let mut truncated = 0;
    for mut row in rows.into_iter().take(limit) {
        let clipped = row.len() > 8192;
        if clipped {
            row.truncate(row.floor_char_boundary(8192));
        }
        let bytes = serde_json::to_vec(&row)?.len() + 1;
        if bytes > budget {
            break;
        }
        budget -= bytes;
        truncated += usize::from(clipped);
        lines.push(row);
    }
    let next = offset
        .checked_add(lines.len())
        .context("invalid log offset")?;
    Ok(
        json!({"lines":lines,"next_offset":next,"has_more":lines.len()<count,"truncated_lines":truncated}),
    )
}
