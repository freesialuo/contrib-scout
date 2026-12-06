//! `sync` of a repository another agent is syncing: skipped, with a warning
//! and `meta.partial`, since its index may be stale.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::models::{PolicyMark, PolicyScope, Stance};
use contrib_scout_core::store::Store;
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[test]
fn a_sync_skipped_for_another_syncer_is_partial() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sync-locked-{}-{unique}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let db = root.join("scout.db");
    // Give up on the lock at once; a missing `gh` keeps any request offline.
    fs::write(
        root.join("config.toml"),
        format!(
            "lock_wait = '0s'\ngh_path = '{}'\n",
            root.join("no-gh").display()
        ),
    )
    .unwrap();
    // A Bans mark skips the metadata refresh, so the run sends no request
    // and the lock is the only reason for `partial`.
    let now = Utc::now();
    let mut store = Store::open(&db).unwrap();
    store
        .put_mark(&PolicyMark {
            target: "a/b".parse().unwrap(),
            stance: Stance::Bans,
            scope: PolicyScope::default(),
            requirements: Vec::new(),
            evidence: Vec::new(),
            note: "no AI".into(),
            marked_by: "agent-a".parse().unwrap(),
            marked_at: now,
            expires_at: now + TimeDelta::days(90),
        })
        .unwrap();
    // Another agent holds the repository's sync lock.
    let held = store.lock_scope("sync a/b", Duration::ZERO).unwrap();
    assert!(held.is_some());

    let output: Output = Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
        .current_dir(&root)
        .env("CONTRIB_SCOUT_CONFIG", root.join("config.toml"))
        .env("CONTRIB_SCOUT_DB", &db)
        .env_remove("CONTRIB_SCOUT_AGENT")
        .env("NO_COLOR", "1")
        .args(["--json", "sync", "a/b"])
        .output()
        .unwrap();
    drop(held);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        envelope["data"]["repos"][0]["skipped"], "locked",
        "{envelope}"
    );
    assert_eq!(
        envelope["data"]["repos"][0]["profile"]["reason"],
        "policy_bans"
    );
    assert_eq!(envelope["meta"]["requests"], 0);
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    assert_eq!(
        envelope["meta"]["warnings"],
        serde_json::json!(["another agent is syncing a/b; skipped"])
    );
}
