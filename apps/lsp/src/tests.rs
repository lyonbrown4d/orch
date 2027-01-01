use super::*;

#[test]
fn hover_only_describes_keys() {
    let text = "  resources = '1/2Gi'";
    assert!(
        hover(
            Path::new("app.orch"),
            text,
            &json!({"line":0,"character":4})
        )
        .is_some()
    );
    assert!(
        hover(
            Path::new("app.orch"),
            text,
            &json!({"line":0,"character":17})
        )
        .is_none()
    );
}

#[test]
fn lifecycle_keys_have_completion_help() {
    let items = completions(Path::new("app.orch"), "[service.web]\n", 1);
    for field in [
        "kind",
        "health_path",
        "health_exec",
        "rollout_order",
        "rollout_deadline_secs",
        "restart_policy",
    ] {
        assert!(
            items
                .iter()
                .any(|item| item["label"] == field && item["documentation"].is_string())
        );
    }
}

#[test]
fn current_buffer_produces_and_clears_diagnostics() {
    let path = document_path("file:///work/dirty.orch#tag");
    let bad = "name='demo'\n[service.web]\nimage = ?\n";
    assert_eq!(diagnose(path, bad)[0]["range"]["start"]["line"], 2);
    let good = bad.replace('?', "'nginx'");
    assert!(diagnose(path, &good).is_empty());
    assert!(
        completions(path, &good, 2)
            .iter()
            .any(|item| item["insertText"] == "ports = ")
    );
}

const URI: &str = "file:///docs/work.orch";
const SAMPLE: &str = "name='demo'\n[service.db]\nimage='postgres'\n[service.db.health.readiness]\nport=5432\n[service.api]\nimage='nginx'\ncommand=['db'] # db\ndepends_on=['db']\n";

fn query(method: &str, source: &str, mut params: Value) -> Value {
    params["textDocument"] = json!({"uri":URI});
    let request = lsp_server::Request::new(1.into(), format!("textDocument/{method}"), params);
    let response = respond(
        request,
        &HashMap::from([(URI.to_owned(), source.to_owned())]),
    );
    assert!(response.error.is_none(), "{response:?}");
    response.result.unwrap()
}

#[test]
fn service_navigation_uses_only_declarations_and_dependency_edges() {
    let pos = json!({"position":{"line":8,"character":14}});
    let def = query("definition", SAMPLE, pos);
    assert_eq!(def["range"]["start"], json!({"line":1,"character":9}));
    let refs = query(
        "references",
        SAMPLE,
        json!({"position":{"line":1,"character":10},"context":{"includeDeclaration":false}}),
    );
    assert_eq!(refs.as_array().unwrap().len(), 1);
    assert_eq!(refs[0]["range"]["start"]["line"], 8);
    let result = query(
        "rename",
        SAMPLE,
        json!({"position":{"line":8,"character":14},"newName":"main.db"}),
    );
    let edits = result["changes"][URI].as_array().unwrap();
    assert_eq!(edits.len(), 3);
    assert_eq!(edits[0]["newText"], "\"main.db\"");
    assert!(
        navigation::query(
            URI,
            SAMPLE,
            "textDocument/rename",
            &json!({"position":{"line":1,"character":10},"newName":"api"})
        )
        .is_err()
    );
    assert!(
        query(
            "definition",
            SAMPLE,
            json!({"position":{"line":7,"character":11}})
        )
        .is_null()
    );
}

#[test]
fn folds_and_symbols_track_tables() {
    let symbols = query("documentSymbol", SAMPLE, json!({}));
    assert_eq!(symbols.as_array().unwrap().len(), 2);
    assert_eq!(symbols[0]["name"], "db");
    let ranges = query("foldingRange", SAMPLE, json!({}));
    assert_eq!(ranges.as_array().unwrap().len(), 3);
    assert_eq!(ranges[1]["startLine"], 3);
    assert_eq!(ranges[1]["endLine"], 4);
}

#[test]
fn typo_actions_revalidate_current_document() {
    for (before, after, expected, line) in [
        ("port=5432", "portt=5432", "\"port\"", 4),
        ("depends_on=['db']", "depends_on=['dba']", "\"db\"", 8),
    ] {
        let text = SAMPLE.replace(before, after);
        let diag = diagnose(document_path(URI), &text);
        assert_eq!(diag[0]["range"]["start"]["line"], line, "{diag:?}");
        let fix = query("codeAction", &text, json!({"range":diag[0]["range"]}));
        assert_eq!(fix[0]["edit"]["changes"][URI][0]["newText"], expected);
        let other = query(
            "codeAction",
            &text,
            json!({"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}}}),
        );
        assert_eq!(other, json!([]));
    }
}

#[test]
fn completions_match_phase_and_compose_resource_context() {
    for (path, text, keys) in [
        (
            "app.orch",
            "[service.web]\n",
            &["candidates", "external_volumes", "health", "labels"][..],
        ),
        (
            "app.orch",
            "[service.web.health]\n",
            &["startup", "readiness", "liveness"],
        ),
        (
            "app.orch",
            "[service.web.health.liveness]\n",
            &["exec", "path", "port", "interval_ms", "retries"],
        ),
        (
            "compose.yaml",
            "services:\n  web:\n    ",
            &["networks", "labels", "deploy"],
        ),
        (
            "compose.yaml",
            "services:\n  web:\n    deploy:\n      resources:\n        ",
            &["limits", "reservations"],
        ),
        (
            "compose.yaml",
            "services:\n  web:\n    deploy:\n      resources:\n        limits:\n          ",
            &["cpus", "memory"],
        ),
    ] {
        let items = completions(Path::new(path), text, text.matches('\n').count());
        for key in keys {
            assert!(
                items
                    .iter()
                    .any(|i| i["label"] == *key && i["documentation"].is_string()),
                "{text:?} lacks {key}"
            );
        }
    }
}

#[test]
fn utf16_inline_probe_and_source_spans() {
    let text = "[service.web]\r\nhealth = { readiness = { path = '/😀', port = 81 } }";
    let index = syntax::Index::new(text);
    let offset = text.find("port").unwrap();
    let pos = index.position(offset);
    assert_eq!(index.offset(&pos), Some(offset));
    assert_eq!(
        pos["character"],
        text.lines()
            .nth(1)
            .unwrap()
            .split_once("port")
            .unwrap()
            .0
            .encode_utf16()
            .count()
    );
    let help = hover(document_path(URI), text, &pos).unwrap();
    assert!(
        help["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("probe")
    );
    let mut invalid = pos.clone();
    invalid["character"] = json!(
        index.position(text.find('😀').unwrap())["character"]
            .as_u64()
            .unwrap()
            + 1
    );
    assert_eq!(index.offset(&invalid), None);
}

#[test]
fn dependency_completions_avoid_self_and_duplicate_headers() {
    let pos = json!({"position":{"line":8,"character":14}});
    let items = query("completion", SAMPLE, pos.clone());
    assert_eq!(items.as_array().unwrap().len(), 1);
    assert_eq!(items[0]["label"], "db");
    assert_eq!(items[0]["textEdit"]["newText"], "\"db\"");
    let info = query("hover", SAMPLE, pos);
    assert!(
        info["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("line 2")
    );
}
