//! `sync --full` argument handling: it needs GitHub, so `--offline` is a
//! usage error (exit 2) before anything is opened or sent.

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn run(root: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
        .current_dir(root)
        .env("CONTRIB_SCOUT_CONFIG", root.join("config.toml"))
        .env("CONTRIB_SCOUT_DB", root.join("scout.db"))
        .env_remove("CONTRIB_SCOUT_AGENT")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn full_with_offline_is_a_usage_error() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sync-full-{}-{unique}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    for args in [
        &["--json", "--offline", "sync", "--full", "a/b"][..],
        &["--json", "sync", "--full", "--all-tracked", "--offline"][..],
    ] {
        let output = run(&root, args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        let envelope: Value =
            serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
        assert_eq!(envelope["error"]["code"], "usage", "{args:?}");
        let message = envelope["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("--full"), "{message}");
    }
    // Plain `--offline` sync still works (zero requests).
    let output = run(&root, &["--json", "--offline", "sync", "a/b"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// Two tracked repositories: `o/a` fully listed 5h ago but synced 1h ago,
/// `o/b` fully listed 1h ago but synced 5h ago. Returns `data` of
/// `sync --all-tracked [--full]` (a missing `gh` keeps every request offline).
fn all_tracked(full: bool) -> Value {
    use chrono::{TimeDelta, Utc};
    use contrib_scout_core::store::{Store, SyncState};
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sync-full-order-{}-{unique}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.toml"),
        format!("gh_path = '{}'\n", root.join("no-gh").display()),
    )
    .unwrap();
    let now = Utc::now();
    let ago = |hours: i64| Some(now - TimeDelta::hours(hours));
    let mut store = Store::open(root.join("scout.db")).unwrap();
    for (name, full_at, synced_at) in [("o/a", 5, 1), ("o/b", 1, 5)] {
        let repo = name.parse().unwrap();
        store.add_tracked(&repo, None, now).unwrap();
        let state = SyncState {
            since: ago(synced_at),
            last_full_at: ago(full_at),
            last_sync_at: ago(synced_at),
            ..SyncState::default()
        };
        store.save_sync_state(&repo, &state).unwrap();
    }
    drop(store);
    let mut args = vec!["--json", "--fresh", "sync", "--all-tracked"];
    if full {
        args.push("--full");
    }
    let output = run(&root, &args);
    let envelope: Value = serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim())
        .unwrap_or_else(|_| panic!("{output:?}"));
    envelope["data"].clone()
}

/// The repositories in sync order: the reports, or the failures when every
/// repository failed.
fn order(data: &Value) -> Vec<String> {
    let listed = match data["repos"].as_array() {
        Some(repos) if !repos.is_empty() => repos,
        _ => data["failed"].as_array().unwrap(),
    };
    listed
        .iter()
        .map(|entry| entry["repo"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn all_tracked_full_serves_the_oldest_full_listing_first() {
    let data = all_tracked(true);
    assert_eq!(data["order"], "oldest_full_first", "{data}");
    assert_eq!(order(&data), ["o/a", "o/b"], "{data}");
    // The plain order goes by `last_sync_at` instead.
    let data = all_tracked(false);
    assert_eq!(data["order"], "stalest_first", "{data}");
    assert_eq!(order(&data), ["o/b", "o/a"], "{data}");
}
