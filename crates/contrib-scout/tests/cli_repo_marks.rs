//! `repo mark|unmark|marks`, and how `skip` / `good` repository marks show up
//! in `issue inbox`, `candidates` and `status`; zero requests.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::issue_marks::{IssueMark, IssueVerdict};
use contrib_scout_core::models::{IssueRow, IssueState};
use contrib_scout_core::store::Store;
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
            .current_dir(&self.root)
            .env("CONTRIB_SCOUT_CONFIG", self.root.join("config.toml"))
            .env("CONTRIB_SCOUT_DB", self.root.join("scout.db"))
            .env_remove("CONTRIB_SCOUT_AGENT")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    /// `--json` output of a successful, zero-request command.
    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
        assert_eq!(envelope["meta"]["requests"], 0, "zero requests: {envelope}");
        envelope
    }

    fn store(&self) -> Store {
        Store::open(self.root.join("scout.db")).unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Issue refs of `data[key]`, in output order.
fn refs(data: &Value, key: &str) -> Vec<String> {
    data[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key}: {data}"))
        .iter()
        .map(|c| c["issue"]["issue"].as_str().unwrap().to_owned())
        .collect()
}

/// An open `good first issue` with one comment, updated `updated_days_ago`.
fn row(issue: &str, updated_days_ago: i64) -> (IssueRow, Value) {
    let now = Utc::now();
    (
        IssueRow {
            issue: issue.parse().unwrap(),
            title: format!("title of {issue}"),
            state: IssueState::Open,
            labels: vec!["good first issue".into()],
            assignees: Vec::new(),
            comments: 1,
            created_at: Some(now - TimeDelta::days(updated_days_ago)),
            updated_at: now - TimeDelta::days(updated_days_ago),
            fetched_at: now,
        },
        json!({}),
    )
}

#[test]
fn mark_unmark_and_list_repository_marks() {
    let fixture = Fixture::new("repo-marks-cli");
    // An agent id is required, as for `issue mark`.
    let output = fixture.run(&["repo", "mark", "o/r", "--verdict", "skip", "--note", "n"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    // The note is checked like an issue mark's.
    let output = fixture.run(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "o/r",
        "--verdict",
        "skip",
        "--note",
        "two\nlines",
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");

    let output = fixture.run(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "o/r",
        "--verdict",
        "skip",
        "--note",
        "too much setup",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        stdout(&output).contains("Marked o/r skip: too much setup"),
        "{output:?}"
    );
    // A repository mark is a plain notebook entry: no AI-policy reminder.
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("policy"),
        "{output:?}"
    );

    let replaced = fixture.json(&[
        "--agent",
        "a2",
        "repo",
        "mark",
        "O/R",
        "--verdict",
        "good",
        "--note",
        "fast reviews",
    ]);
    let data = &replaced["data"];
    assert_eq!(data["mark"]["repo"], "O/R", "{data}");
    assert_eq!(data["mark"]["verdict"], "good", "{data}");
    assert_eq!(data["mark"]["note"], "fast reviews", "{data}");
    assert_eq!(data["mark"]["marked_by"], "a2", "{data}");
    assert!(data["mark"]["marked_at"].is_string(), "{data}");
    assert_eq!(data["replaced"]["verdict"], "skip", "{data}");
    assert_eq!(data["replaced"]["note"], "too much setup", "{data}");
    assert_eq!(data["replaced"]["marked_by"], "a1", "{data}");

    fixture.json(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "x/y",
        "--verdict",
        "skip",
        "--note",
        "archived soon",
    ]);
    let first = fixture.json(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "p/q",
        "--verdict",
        "skip",
        "--note",
        "first",
    ]);
    assert_eq!(first["data"]["replaced"], Value::Null);

    let all = fixture.json(&["repo", "marks"]);
    assert_eq!(all["data"].as_array().unwrap().len(), 3, "{all}");
    let skips = fixture.json(&["repo", "marks", "--verdict", "skip"]);
    let repos: Vec<&str> = skips["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["repo"].as_str().unwrap())
        .collect();
    assert_eq!(repos.len(), 2, "{skips}");
    assert!(repos.contains(&"x/y") && repos.contains(&"p/q"), "{skips}");
    let human = stdout(&fixture.run(&["repo", "marks", "--verdict", "good"]));
    assert!(human.contains("O/R good — \"fast reviews\""), "{human}");

    let removed = fixture.json(&["--agent", "a1", "repo", "unmark", "o/r"]);
    assert_eq!(removed["data"]["removed"]["verdict"], "good", "{removed}");
    let again = fixture.json(&["--agent", "a1", "repo", "unmark", "o/r"]);
    assert_eq!(again["data"], json!({"removed": null}), "{again}");
    let output = fixture.run(&["--agent", "a1", "repo", "unmark", "o/r"]);
    assert!(stdout(&output).contains("o/r had no mark"), "{output:?}");
    let human = stdout(&fixture.run(&["repo", "marks", "--verdict", "good"]));
    assert!(human.contains("No repository marks."), "{human}");
}

#[test]
fn an_unreadable_repository_mark_is_left_out_with_a_warning() {
    let fixture = Fixture::new("repo-marks-unreadable");
    fixture.json(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "o/r",
        "--verdict",
        "good",
        "--note",
        "fine",
    ]);
    let conn = rusqlite::Connection::open(fixture.root.join("scout.db")).unwrap();
    conn.execute(
        "INSERT INTO repo_marks (repo, verdict, note, marked_by, marked_at)
         VALUES ('n/ew', 'someday', 'from a newer version', 'a9', 0)",
        [],
    )
    .unwrap();
    let list = fixture.json(&["repo", "marks"]);
    assert_eq!(list["data"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["meta"]["partial"], true, "{list}");
    assert!(
        list["meta"]["warnings"][0]
            .as_str()
            .unwrap()
            .contains("unreadable repository mark"),
        "{list}"
    );
}

/// - s/kip (marked skip): s/kip#1, s/kip#2;
/// - g/ood (marked good): g/ood#3, updated 20 days ago (lower score);
/// - p/lain: p/lain#4 updated 1 day ago (higher score), p/lain#5 shortlisted,
///   updated 60 days ago (lowest score).
fn seeded(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let shortlisted = row("p/lain#5", 60);
    store
        .save_issues(&[
            row("s/kip#1", 1),
            row("s/kip#2", 1),
            row("g/ood#3", 20),
            row("p/lain#4", 1),
            shortlisted.clone(),
        ])
        .unwrap();
    store
        .put_issue_mark(&IssueMark {
            issue: shortlisted.0.issue.clone(),
            verdict: IssueVerdict::Shortlist,
            reason: None,
            note: "worth it".into(),
            seen_updated_at: Some(shortlisted.0.updated_at),
            seen_comments: Some(shortlisted.0.comments),
            marked_by: "a1".parse().unwrap(),
            marked_at: Utc::now(),
            expires_at: None,
        })
        .unwrap();
    drop(store);
    fixture.json(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "s/kip",
        "--verdict",
        "skip",
        "--note",
        "no tests",
    ]);
    fixture.json(&[
        "--agent",
        "a1",
        "repo",
        "mark",
        "g/ood",
        "--verdict",
        "good",
        "--note",
        "kind reviews",
    ]);
    fixture
}

#[test]
fn inbox_leaves_out_skip_repositories_and_tags_good_ones() {
    let fixture = seeded("repo-marks-inbox");
    let inbox = fixture.json(&["--agent", "a1", "issue", "inbox"]);
    let data = &inbox["data"];
    let mut new = refs(data, "new");
    new.sort();
    assert_eq!(new, ["g/ood#3", "p/lain#4"], "{data}");
    assert_eq!(data["counts"]["repo_skipped"], 2, "{data}");
    assert_eq!(data["counts"]["new"], 2, "{data}");
    for entry in data["new"].as_array().unwrap() {
        if entry["issue"]["issue"] == "g/ood#3" {
            assert_eq!(entry["repo_mark"]["verdict"], "good", "{entry}");
            assert_eq!(entry["repo_mark"]["note"], "kind reviews", "{entry}");
        } else {
            assert!(entry.get("repo_mark").is_none(), "{entry}");
        }
    }
    let human = stdout(&fixture.run(&["--agent", "a1", "issue", "inbox"]));
    assert!(
        human.contains("Excluded 2 issues in repositories marked skip"),
        "{human}"
    );
}

#[test]
fn candidates_exclude_skip_repositories_and_rank_good_ones_after_the_shortlist() {
    let fixture = seeded("repo-marks-candidates");
    let pool = fixture.json(&["--agent", "a1", "candidates"]);
    let data = &pool["data"];
    // Shortlisted first, then the good repository, then the rest by score.
    assert_eq!(
        refs(data, "candidates"),
        ["p/lain#5", "g/ood#3", "p/lain#4"],
        "{data}"
    );
    assert_eq!(data["excluded_repo_skipped"], 2, "{data}");
    assert_eq!(data["candidates"][1]["repo_mark"]["verdict"], "good");
    assert!(data["candidates"][2].get("repo_mark").is_none(), "{data}");
    let human = stdout(&fixture.run(&["--agent", "a1", "candidates"]));
    assert!(
        human.contains("Excluded 2 issues in repositories marked skip"),
        "{human}"
    );

    let all = fixture.json(&["--agent", "a1", "candidates", "--include-marked"]);
    let data = &all["data"];
    assert_eq!(data["excluded_repo_skipped"], 0, "{data}");
    let listed = refs(data, "candidates");
    assert_eq!(listed.len(), 5, "{data}");
    assert_eq!(listed[..2], ["p/lain#5", "g/ood#3"], "{data}");
    for entry in data["candidates"].as_array().unwrap() {
        if entry["issue"]["issue"]
            .as_str()
            .unwrap()
            .starts_with("s/kip")
        {
            assert_eq!(entry["repo_mark"]["verdict"], "skip", "{entry}");
        }
    }
}

#[test]
fn status_lists_good_repositories() {
    let fixture = seeded("repo-marks-status");
    let status = fixture.json(&["--agent", "a1", "status"]);
    let good = &status["data"]["good_repos"];
    assert_eq!(good.as_array().unwrap().len(), 1, "{good}");
    assert_eq!(good[0]["repo"], "g/ood");
    assert_eq!(good[0]["note"], "kind reviews");
    assert_eq!(good[0]["marked_by"], "a1");
    assert!(good[0]["marked_at"].is_string());
    let human = stdout(&fixture.run(&["--agent", "a1", "status"]));
    assert!(human.contains("g/ood good — \"kind reviews\""), "{human}");
}
