//! `tracked_status`: sync health of tracked repositories (`track list`, `doctor`).

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::models::{IssueRef, IssueRow, IssueState};
use contrib_scout_core::store::{tracked::sync_is_stale, Store, SyncState};
use contrib_scout_core::RepoName;
use serde_json::json;
use std::time::Duration;

const HOUR: Duration = Duration::from_secs(3600);

fn repo(name: &str) -> RepoName {
    name.parse().unwrap()
}

fn row(repo_name: &str, number: u64, state: IssueState, now: DateTime<Utc>) -> IssueRow {
    IssueRow {
        issue: IssueRef::new(repo(repo_name), number),
        title: format!("Issue {number}"),
        state,
        labels: Vec::new(),
        assignees: Vec::new(),
        comments: 0,
        created_at: Some(now),
        updated_at: now,
        fetched_at: now,
    }
}

#[test]
fn never_synced_repos_have_null_sync_fields_and_are_stale() {
    let mut store = Store::memory().unwrap();
    let now = Utc::now();
    store
        .add_tracked(&repo("o/never"), Some(&"a1".parse().unwrap()), now)
        .unwrap();
    let status = store.tracked_status(now, HOUR).unwrap();
    assert_eq!(status.len(), 1);
    let entry = &status[0];
    assert_eq!(entry.tracked.repo, repo("o/never"));
    assert_eq!(entry.last_sync_at, None);
    assert_eq!(entry.partial, None);
    assert_eq!(entry.open_issues, None);
    assert!(entry.stale);
    assert!(entry.never_synced());

    let value = serde_json::to_value(entry).unwrap();
    assert_eq!(value["repo"], "o/never");
    assert_eq!(value["added_by"], "a1");
    assert!(value["added_at"].is_string());
    assert_eq!(value["last_sync_at"], serde_json::Value::Null);
    assert_eq!(value["partial"], serde_json::Value::Null);
    assert_eq!(value["open_issues"], serde_json::Value::Null);
    assert_eq!(value["stale"], true);
}

#[test]
fn synced_repos_report_last_sync_partial_open_issues_and_staleness() {
    let mut store = Store::memory().unwrap();
    let now = Utc::now();
    for name in ["o/fresh", "o/old", "o/partial"] {
        store.add_tracked(&repo(name), None, now).unwrap();
    }
    let complete = |at| SyncState {
        since: Some(at),
        last_full_at: Some(at),
        last_sync_at: Some(at),
        partial: false,
        pass_started_at: None,
        full_cursor: None,
    };
    let recent = now - TimeDelta::minutes(5);
    store
        .save_sync_state(&repo("o/fresh"), &complete(recent))
        .unwrap();
    store
        .save_sync_state(&repo("O/OLD"), &complete(now - TimeDelta::hours(3)))
        .unwrap();
    store
        .save_sync_state(
            &repo("o/partial"),
            &SyncState {
                partial: true,
                pass_started_at: Some(recent),
                ..complete(recent)
            },
        )
        .unwrap();
    // Two open issues and one closed one in o/fresh, plus a stored PR row.
    let mut pr = json!({"number": 4, "pull_request": {"url": "x"}});
    pr["state"] = json!("open");
    store
        .save_issues(&[
            (
                row("o/fresh", 1, IssueState::Open, now),
                json!({"number": 1}),
            ),
            (
                row("o/fresh", 2, IssueState::Open, now),
                json!({"number": 2}),
            ),
            (
                row("o/fresh", 3, IssueState::Closed, now),
                json!({"number": 3}),
            ),
            (row("o/fresh", 4, IssueState::Open, now), pr),
            (
                row("o/other", 1, IssueState::Open, now),
                json!({"number": 1}),
            ),
        ])
        .unwrap();

    let status = store.tracked_status(now, HOUR).unwrap();
    let names: Vec<String> = status.iter().map(|s| s.tracked.repo.to_string()).collect();
    assert_eq!(names, ["o/fresh", "o/old", "o/partial"]);

    let fresh = &status[0];
    assert_eq!(
        fresh.last_sync_at.map(|t| t.timestamp()),
        Some(recent.timestamp())
    );
    assert_eq!(fresh.partial, Some(false));
    assert_eq!(
        fresh.open_issues,
        Some(2),
        "closed issues and PRs are not counted"
    );
    assert!(!fresh.stale);
    assert!(!fresh.never_synced());

    let old = &status[1];
    assert_eq!(old.open_issues, Some(0));
    assert_eq!(old.partial, Some(false));
    assert!(old.stale, "older than the issue-index TTL");

    let partial = &status[2];
    assert_eq!(partial.partial, Some(true));
    assert!(
        partial.stale,
        "a partial pass is resumed regardless of the TTL"
    );
}

#[test]
fn staleness_matches_the_sync_ttl_rule() {
    let now = Utc::now();
    assert!(sync_is_stale(None, false, now, HOUR));
    assert!(!sync_is_stale(
        Some(now - TimeDelta::minutes(59)),
        false,
        now,
        HOUR
    ));
    assert!(sync_is_stale(
        Some(now - TimeDelta::hours(1)),
        false,
        now,
        HOUR
    ));
    assert!(sync_is_stale(
        Some(now - TimeDelta::minutes(1)),
        true,
        now,
        HOUR
    ));
    assert!(sync_is_stale(Some(now), false, now, Duration::ZERO));
}
