//! `--ndjson`: one envelope per output record for every list-shaped command,
//! a final summary envelope for object `data`, and `--json` unchanged.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::models::{
    GateKind, GateRaw, GateReport, GateVerdict, IssueRow, IssueState,
};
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

    fn store(&self) -> Store {
        Store::open(self.root.join("scout.db")).unwrap()
    }

    /// `--ndjson` envelopes of a successful run (exit 0 or 10), each parsed on its own.
    fn ndjson(&self, args: &[&str]) -> Vec<Value> {
        let mut all = vec!["--ndjson"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        assert!(
            matches!(output.status.code(), Some(0 | 10)),
            "{args:?}: {output:?}"
        );
        let text = String::from_utf8(output.stdout).unwrap();
        let envelopes: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
            .collect();
        assert!(!envelopes.is_empty(), "at least one envelope: {args:?}");
        for envelope in &envelopes {
            assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
            assert!(envelope["meta"].is_object(), "{envelope}");
            assert!(envelope["meta"]["as_of"].is_string(), "{envelope}");
            assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
        }
        // Every envelope carries the same meta.
        assert!(
            envelopes.windows(2).all(|w| w[0]["meta"] == w[1]["meta"]),
            "{envelopes:?}"
        );
        envelopes
    }

    /// The one `--json` envelope of a successful run.
    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        assert!(
            matches!(output.status.code(), Some(0 | 10)),
            "{args:?}: {output:?}"
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        serde_json::from_str(&text).unwrap()
    }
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
            fetched_at: now,
        },
        json!({}),
    )
}

/// Three open issues; `a/one#1` is claimed by agent-b, `a/one#2` by agent-a.
fn seeded(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    store
        .save_issues(&[row("a/one#1"), row("a/one#2"), row("b/two#3")])
        .unwrap();
    let now = Utc::now();
    for (issue, agent) in [("a/one#1", "agent-b"), ("a/one#2", "agent-a")] {
        store
            .claim_issue(
                &issue.parse().unwrap(),
                &agent.parse().unwrap(),
                now,
                now + TimeDelta::hours(1),
                None,
            )
            .unwrap();
    }
    fixture
}

fn data(envelopes: &[Value]) -> Vec<Value> {
    envelopes.iter().map(|e| e["data"].clone()).collect()
}

/// Puts the record envelopes back into the summary's `key` array.
fn rebuild(envelopes: &[Value], key: &str) -> Value {
    let (summary, records) = envelopes.split_last().unwrap();
    let mut rebuilt = summary["data"].clone();
    assert_eq!(rebuilt[key], json!([]), "summary holds an empty {key}");
    rebuilt[key] = Value::Array(data(records));
    rebuilt
}

/// `meta` minus `as_of`, which differs between two runs.
fn stable_meta(envelope: &Value) -> Value {
    let mut meta = envelope["meta"].clone();
    meta.as_object_mut().unwrap().remove("as_of");
    meta
}

#[test]
fn candidates_one_envelope_per_candidate_then_a_summary() {
    let fixture = seeded("ndjson-candidates");
    let args = ["--agent", "agent-a", "candidates"];
    let envelopes = fixture.ndjson(&args);
    // Two visible candidates, then the summary with the counters.
    assert_eq!(envelopes.len(), 3, "{envelopes:?}");
    let mut issues: Vec<&str> = envelopes[..2]
        .iter()
        .map(|e| e["data"]["issue"]["issue"].as_str().unwrap())
        .collect();
    issues.sort_unstable();
    assert_eq!(issues, ["a/one#2", "b/two#3"]);
    for record in &envelopes[..2] {
        assert!(record["data"]["score"].is_number(), "{record}");
        assert!(record["data"].get("candidates").is_none(), "{record}");
    }
    let summary = &envelopes[2]["data"];
    assert_eq!(summary["candidates"], json!([]));
    assert_eq!(summary["excluded_claimed"], 1);
    assert_eq!(summary["excluded_marked"], 0);
    assert_eq!(summary["excluded_skipped"], 0);

    // `--json`: one envelope with the whole data; the NDJSON pieces rebuild it.
    let whole = fixture.json(&args);
    assert_eq!(whole["data"]["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(rebuild(&envelopes, "candidates"), whole["data"]);
    assert_eq!(stable_meta(&envelopes[0]), stable_meta(&whole));
}

#[test]
fn empty_lists_still_write_one_envelope() {
    let fixture = Fixture::new("ndjson-empty");
    // Object data with no records: just the summary.
    let envelopes = fixture.ndjson(&["candidates"]);
    assert_eq!(envelopes.len(), 1, "{envelopes:?}");
    assert_eq!(envelopes[0]["data"]["candidates"], json!([]));
    assert_eq!(envelopes[0]["data"]["excluded_claimed"], 0);
    assert_eq!(
        envelopes[0]["data"],
        fixture.json(&["candidates"])["data"],
        "the summary of an empty list is the --json data"
    );
    // Top-level array commands: one envelope with `data: []`, as before.
    for args in [
        &["claim", "list"][..],
        &["--offline", "gate", "log"],
        &["--offline", "policy", "list"],
        &["--offline", "policy", "due"],
        &["track", "list"],
        &["issue", "marks"],
    ] {
        let envelopes = fixture.ndjson(args);
        assert_eq!(data(&envelopes), [json!([])], "{args:?}");
    }
}

#[test]
fn claim_list_is_one_envelope_per_claim_as_before() {
    let fixture = seeded("ndjson-claims");
    let envelopes = fixture.ndjson(&["claim", "list"]);
    assert_eq!(envelopes.len(), 2, "{envelopes:?}");
    let agents: Vec<&str> = envelopes
        .iter()
        .map(|e| e["data"]["agent"].as_str().unwrap())
        .collect();
    let mut sorted = agents.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, ["agent-a", "agent-b"]);
    assert!(envelopes.iter().all(|e| e["data"]["status"] == "active"));
    // `--json` keeps the top-level array; no summary is added for arrays.
    let whole = fixture.json(&["claim", "list"]);
    assert_eq!(whole["data"], Value::Array(data(&envelopes)));
}

#[test]
fn gate_log_is_one_envelope_per_decision() {
    let fixture = Fixture::new("ndjson-gate-log");
    {
        let mut store = fixture.store();
        for (agent, verdict) in [("a1", GateVerdict::Pass), ("a2", GateVerdict::Blocked)] {
            store
                .log_gate(&GateReport {
                    kind: GateKind::Start,
                    issue: "a/b#1".parse().unwrap(),
                    agent: agent.parse().unwrap(),
                    verdict,
                    blocked_by: Vec::new(),
                    observations: Vec::new(),
                    requirements: Vec::new(),
                    checklist: Vec::new(),
                    after_pr: Vec::new(),
                    claim: None,
                    viewer: Some("me".into()),
                    approval_url: None,
                    error: None,
                    raw: GateRaw::default(),
                    as_of: Utc::now(),
                })
                .unwrap();
        }
    }
    let envelopes = fixture.ndjson(&["--offline", "gate", "log"]);
    let summary: Vec<(String, String)> = envelopes
        .iter()
        .map(|e| {
            (
                e["data"]["agent"].as_str().unwrap().to_owned(),
                e["data"]["verdict"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("a2".to_owned(), "blocked".to_owned()),
            ("a1".to_owned(), "pass".to_owned())
        ]
    );
    let whole = fixture.json(&["--offline", "gate", "log"]);
    assert_eq!(whole["data"], Value::Array(data(&envelopes)));
}

#[test]
fn policy_list_is_one_envelope_per_mark() {
    let fixture = Fixture::new("ndjson-policy-list");
    for (target, stance) in [("acme/widget", "bans"), ("acme", "allows")] {
        fixture.json(&[
            "--offline",
            "--agent",
            "agent-a",
            "policy",
            "set",
            target,
            "--stance",
            stance,
            "--evidence",
            "https://example.org/ai-policy",
            "--note",
            "note",
        ]);
    }
    let envelopes = fixture.ndjson(&["--offline", "policy", "list"]);
    let targets: Vec<&str> = envelopes
        .iter()
        .map(|e| e["data"]["target"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(targets, ["acme", "acme/widget"]);
    let whole = fixture.json(&["--offline", "policy", "list"]);
    assert_eq!(whole["data"], Value::Array(data(&envelopes)));
}

#[test]
fn sync_is_one_envelope_per_repo_then_a_summary_with_failures() {
    let fixture = Fixture::new("ndjson-sync");
    let args = ["--offline", "sync", "a/b", "c/d"];
    let envelopes = fixture.ndjson(&args);
    assert_eq!(envelopes.len(), 3, "{envelopes:?}");
    assert_eq!(envelopes[0]["data"]["skipped"], "offline");
    assert_eq!(envelopes[1]["data"]["skipped"], "offline");
    let summary = &envelopes[2]["data"];
    assert_eq!(summary["repos"], json!([]));
    assert!(summary["failed"].is_array(), "{summary}");
    let whole = fixture.json(&args);
    assert_eq!(rebuild(&envelopes, "repos"), whole["data"]);
}

#[test]
fn single_object_commands_write_one_envelope() {
    let fixture = seeded("ndjson-single");
    let envelopes = fixture.ndjson(&["config", "get", "claim_lease"]);
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0]["data"]["key"], "claim_lease");
    let envelopes = fixture.ndjson(&["--agent", "agent-a", "claim", "renew", "a/one#2"]);
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0]["data"]["claim"]["agent"], "agent-a");
}
