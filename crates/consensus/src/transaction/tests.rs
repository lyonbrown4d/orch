use super::{CompareExchange, MAX_KEY_BYTES};
use crate::{Config, Kv};

fn present(key: &str, value: &str) -> (String, Option<String>) {
    (key.to_owned(), Some(value.to_owned()))
}

fn missing(key: &str) -> (String, Option<String>) {
    (key.to_owned(), None)
}

#[tokio::test]
async fn rejected_precondition_cannot_partially_write_or_delete() {
    let temp = tempfile::tempdir().unwrap();
    let kv = Kv::open(Config::single(temp.path())).await.unwrap();
    assert!(
        kv.compare_and_swap(
            vec![missing("job"), missing("lock")],
            vec![present("job", "queued"), present("guard", "current")],
        )
        .await
        .unwrap()
    );

    let claim = |worker| {
        kv.compare_and_swap(
            vec![
                present("guard", "current"),
                present("job", "queued"),
                missing("lock"),
            ],
            vec![
                missing("job"),
                present("lock", worker),
                present(worker, "owner"),
            ],
        )
    };
    let (a, b) = tokio::join!(claim("a"), claim("b"));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a, b);
    let (winner, loser) = if a { ("a", "b") } else { ("b", "a") };
    assert_eq!(kv.get("job").await.unwrap(), None);
    assert_eq!(kv.get("guard").await.unwrap().as_deref(), Some("current"));
    assert_eq!(kv.get("lock").await.unwrap().as_deref(), Some(winner));
    assert_eq!(kv.get(loser).await.unwrap(), None);
    assert_eq!(kv.get(winner).await.unwrap().as_deref(), Some("owner"));

    assert!(
        !kv.compare_and_swap(
            vec![present("lock", winner), present("guard", "stale")],
            vec![missing("lock"), present("job", "queued")],
        )
        .await
        .unwrap()
    );
    assert_eq!(kv.get("lock").await.unwrap().as_deref(), Some(winner));
    assert_eq!(kv.get("job").await.unwrap(), None);
    assert!(!kv.delete("lock", loser.into()).await.unwrap());
    assert!(kv.delete("lock", winner.into()).await.unwrap());
    kv.shutdown().await.unwrap();
    drop(kv);
    let next = Kv::open(Config::single(temp.path())).await.unwrap();
    assert_eq!(next.get("lock").await.unwrap(), None);
    assert_eq!(next.get(winner).await.unwrap().as_deref(), Some("owner"));
    next.shutdown().await.unwrap();
}

#[tokio::test]
async fn prefix_scan_seeks_past_a_deleted_cursor_without_crossing_the_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let kv = Kv::open(Config::single(temp.path())).await.unwrap();
    let keys = ["a", "b/", "b/1", "b/2", "b/猫", "b0", "c"];
    let writes = keys.iter().rev().map(|key| present(key, key)).collect();
    assert!(kv.compare_and_swap(vec![], writes).await.unwrap());
    let first = kv.scan_prefix("b/", None, 2).await.unwrap();
    assert_eq!(
        first,
        [("b/".into(), "b/".into()), ("b/1".into(), "b/1".into())]
    );
    assert!(kv.delete("b/1", "b/1".into()).await.unwrap());
    let second = kv.scan_prefix("b/", Some(&first[1].0), 10).await.unwrap();
    assert_eq!(
        second,
        [("b/2".into(), "b/2".into()), ("b/猫".into(), "b/猫".into())]
    );
    assert!(
        kv.scan_prefix("b/", Some("b/猫"), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(kv.scan_prefix("b/", None, 0).await.unwrap().is_empty());
    assert_eq!(kv.scan_prefix("b/", Some("a"), 1).await.unwrap()[0].0, "b/");
    assert!(
        kv.scan_prefix("b/", Some("c"), 10)
            .await
            .unwrap()
            .is_empty()
    );
    kv.shutdown().await.unwrap();
}

#[test]
fn invalid_batches_are_rejected_before_raft_submission() {
    let dup = vec![missing("lease"), present("lease", "new")];
    assert!(CompareExchange::prepare(dup.clone(), vec![]).is_err());
    assert!(CompareExchange::prepare(vec![], dup).is_err());
    let long = "x".repeat(MAX_KEY_BYTES + 1);
    assert!(CompareExchange::prepare(vec![missing(&long)], vec![]).is_err());
    assert!(CompareExchange::prepare(vec![], vec![missing(&long)]).is_err());
}

#[test]
fn legacy_and_batched_log_entries_can_be_decoded_without_logging_values() {
    let old = r#"{"key":"job","expected":null,"value":"private"}"#;
    assert!(matches!(
        serde_json::from_str::<CompareExchange>(old).unwrap(),
        CompareExchange::Single { .. }
    ));
    let cmd =
        CompareExchange::prepare(vec![present("job", "private")], vec![missing("job")]).unwrap();
    let wire = serde_json::to_string(&cmd).unwrap();
    assert!(!wire.contains("private"));
    assert!(matches!(
        serde_json::from_str::<CompareExchange>(&wire).unwrap(),
        CompareExchange::Batch { .. }
    ));
    assert!(!format!("{cmd:?}").contains("job"));
}
