//! An issue GitHub said is gone (transferred, deleted, converted): `issue
//! show` names the reason with the usual `not_found` code and exit code, and
//! `candidates` no longer offers it. Offline, from a seeded database.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::models::{IssueRow, IssueState};
use contrib_scout_core::store::{CachedResponse, Store};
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

    fn store(&self) -> Store {
        Store::open(self.root.join("scout.db")).unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn row(issue: &str) -> (IssueRow, Value) {
    let now = Utc::now();
    (
        IssueRow {
            issue: issue.parse().unwrap(),
            title: format!("title of {issue}"),
            state: IssueState::Open,
            labels: vec!["good first issue".into()],
            assignees: Vec::new(),
            comments: 0,
            created_at: Some(now - TimeDelta::days(5)),
            updated_at: now - TimeDelta::days(1),
            fetched_at: now - TimeDelta::hours(1),
        },
        json!({}),
    )
}

#[test]
fn a_gone_issue_is_reported_and_left_out_of_candidates() {
    let fixture = Fixture::new("gone-issue");
    {
        let mut store = fixture.store();
        store.save_issues(&[row("o/r#8"), row("o/r#9")]).unwrap();
        // What a network 404 on the detail read leaves behind.
        let now = Utc::now();
        assert!(store
            .mark_issue_gone(&"o/r#9".parse().unwrap(), now)
            .unwrap());
        store
            .save_response(
                &CachedResponse {
                    key: "GET /repos/o/r/issues/9".into(),
                    status: 404,
                    etag: None,
                    last_modified: None,
                    headers: Vec::new(),
                    body: br#"{"message":"Not Found"}"#.to_vec(),
                },
                now,
            )
            .unwrap();
    }

    let output = fixture.run(&["--json", "--offline", "issue", "show", "o/r#9"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(envelope["error"]["code"], "not_found", "{envelope}");
    assert_eq!(envelope["error"]["exit_code"], 1, "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("issue o/r#9 no longer exists in o/r (HTTP 404"),
        "{message}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no longer exists in o/r"), "{stderr}");

    let output = fixture.run(&["--json", "--offline", "candidates"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let listed: Vec<&str> = envelope["data"]["candidates"]
        .as_array()
        .unwrap_or_else(|| panic!("{envelope}"))
        .iter()
        .map(|c| c["issue"]["issue"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["o/r#8"], "{envelope}");
}
