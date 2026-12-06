//! `status`: the zero-request "where am I" summary for a resuming agent.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::models::GateReport;
use contrib_scout_core::store::{Store, SyncState};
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

    fn ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        output
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let output = self.ok(&all);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
        assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
        assert!(envelope.get("error").is_none(), "{envelope}");
        assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
        assert_eq!(envelope["meta"]["served_304"], 0, "{envelope}");
        envelope
    }

    fn policy_set(&self, target: &str, stance: &str, note: &str) {
        self.json(&[
            "--offline",
            "--agent",
            "a1",
            "policy",
            "set",
            target,
            "--stance",
            stance,
            "--evidence",
            "https://example.org/ai-policy",
            "--note",
            note,
        ]);
    }

    fn store(&self) -> Store {
        Store::open(self.root.join("scout.db")).unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn gate(kind: &str, issue: &str, agent: &str, verdict: &str, blocked_by: Value) -> GateReport {
    serde_json::from_value(json!({
        "kind": kind,
        "issue": issue,
        "agent": agent,
        "verdict": verdict,
        "blocked_by": blocked_by,
        "raw": {},
        "as_of": Utc::now() - TimeDelta::minutes(30),
    }))
    .unwrap()
}

fn claim(store: &mut Store, issue: &str, agent: &str, now: DateTime<Utc>, left: TimeDelta) {
    store
        .claim_issue(
            &issue.parse().unwrap(),
            &agent.parse().unwrap(),
            now - TimeDelta::hours(1),
            now + left,
            None,
        )
        .unwrap();
}

fn issues(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|claim| claim["issue"].as_str().unwrap())
        .collect()
}

/// a1 holds o/r#1 (3½ hours left, last gate `pr` blocked) and o/due#2 (40
/// hours left, never gated); a2 holds o/r#3. o/due's mark is due for review,
/// o/r#5 is shortlisted, o/r is tracked with a partial sync.
fn seed() -> Fixture {
    let fixture = Fixture::new("status");
    fixture.ok(&["config", "set", "mark_ttl_restricts", "0s"]);
    fixture.policy_set("o/due", "restricts", "AI only if disclosed");
    fixture.policy_set("o/r", "allows", "AI contributions welcome");
    fixture.json(&[
        "--agent",
        "a2",
        "issue",
        "mark",
        "o/r#5",
        "--verdict",
        "shortlist",
        "--note",
        "Small, well scoped",
    ]);
    fixture.json(&[
        "--agent",
        "a2",
        "issue",
        "mark",
        "o/r#6",
        "--verdict",
        "skip",
        "--reason",
        "too_large",
        "--note",
        "Needs a redesign",
    ]);
    let mut store = fixture.store();
    let now = Utc::now();
    claim(&mut store, "o/r#1", "a1", now, TimeDelta::minutes(210));
    claim(&mut store, "o/due#2", "a1", now, TimeDelta::hours(40));
    claim(&mut store, "o/r#3", "a2", now, TimeDelta::hours(30));
    // A lapsed lease is not a claim any more.
    claim(&mut store, "o/r#4", "a1", now, TimeDelta::minutes(-5));
    store
        .log_gate(&gate("start", "o/r#1", "a1", "pass", json!([])))
        .unwrap();
    let blocked = json!([{ "reason": "approval_missing", "detail": "no approval comment" }]);
    store
        .log_gate(&gate("pr", "o/r#1", "a1", "blocked", blocked))
        .unwrap();
    // Another agent's later decision on the same issue is not a1's last gate.
    store
        .log_gate(&gate("start", "o/r#1", "a2", "blocked", json!([])))
        .unwrap();
    let repo = "o/r".parse().unwrap();
    store
        .add_tracked(&repo, Some(&"a1".parse().unwrap()), now)
        .unwrap();
    let at = now - TimeDelta::hours(2);
    store
        .save_sync_state(
            &repo,
            &SyncState {
                since: Some(at),
                last_full_at: Some(at),
                last_sync_at: Some(at),
                partial: true,
                pass_started_at: Some(at),
                full_cursor: None,
            },
        )
        .unwrap();
    fixture
}

#[test]
fn status_summarizes_own_claims_gates_marks_and_tracking_with_zero_requests() {
    let fixture = seed();
    let envelope = fixture.json(&["--agent", "a1", "status"]);
    let data = &envelope["data"];
    assert_eq!(data["agent"], "a1");

    // Own live claims only, soonest lease first.
    assert_eq!(issues(&data["claims"]), ["o/r#1", "o/due#2"]);
    let first = &data["claims"][0];
    assert_eq!(first["agent"], "a1");
    assert_eq!(first["status"], "active");
    let left = first["expires_in_secs"].as_i64().unwrap();
    assert!((12_000..=12_600).contains(&left), "{first}");
    // 48h default lease: under 12h left is expiring soon.
    assert_eq!(first["expiring_soon"], true);
    assert_eq!(
        first["last_gate"],
        json!({
            "kind": "pr",
            "verdict": "blocked",
            "reasons": [{ "reason": "approval_missing", "detail": "no approval comment" }],
            "as_of": first["last_gate"]["as_of"],
        })
    );
    assert!(first["last_gate"]["as_of"].is_string());
    let second = &data["claims"][1];
    assert_eq!(second["expiring_soon"], false);
    assert_eq!(second["last_gate"], Value::Null);

    assert_eq!(data["other_claims"], 1);

    // The same per-mark object as `policy due`.
    let due = data["policy_due"].as_array().unwrap();
    assert_eq!(due.len(), 1, "{due:?}");
    assert_eq!(due[0]["target"]["name"], "o/due");
    assert_eq!(due[0]["review_due"], true);
    assert_eq!(due[0]["note"], "AI only if disclosed");

    // Shortlist marks `candidates` would list; o/r#5 is not in the local
    // index, so it is only counted.
    assert_eq!(data["shortlisted"], json!([]));
    assert_eq!(
        data["shortlisted_hidden"],
        json!({"closed": 0, "claimed": 0, "not_indexed": 1, "excluded": 0})
    );

    let tracked = data["tracked"].as_array().unwrap();
    assert_eq!(tracked.len(), 1, "{tracked:?}");
    assert_eq!(tracked[0]["repo"], "o/r");
    assert_eq!(tracked[0]["partial"], true);
    assert!(tracked[0]["last_sync_at"].is_string());

    assert_eq!(
        data["next_steps"],
        json!([
            "lease on o/r#1 ends in 3h: run claim renew",
            "last gate pr on o/r#1 was blocked: approval_missing; details in gate log",
            "policy mark on o/due is due for review: re-read it with policy files",
        ])
    );

    // One policy reminder per repository with an own claim.
    let reminders: Vec<(&str, &str)> = envelope["meta"]["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["repo"].as_str().unwrap(), r["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(reminders, [("o/due", "marked"), ("o/r", "marked")]);
    assert!(envelope["meta"]["as_of"].is_string());
}

#[test]
fn status_all_lists_every_claim_but_keeps_next_steps_own() {
    let fixture = seed();
    let own = fixture.json(&["--agent", "a1", "status"]);
    let all = fixture.json(&["--agent", "a1", "status", "--all"]);
    let data = &all["data"];
    assert_eq!(issues(&data["claims"]), ["o/r#1", "o/r#3", "o/due#2"]);
    assert_eq!(data["claims"][1]["agent"], "a2");
    assert_eq!(data["other_claims"], 1);
    // Another agent's claim is reported, not acted on: a2's last gate is its own.
    assert_eq!(data["claims"][1]["last_gate"], Value::Null);
    assert_eq!(data["next_steps"], own["data"]["next_steps"]);
}

#[test]
fn status_without_an_agent_lists_all_claims_and_no_next_steps() {
    let fixture = seed();
    let envelope = fixture.json(&["status"]);
    let data = &envelope["data"];
    assert_eq!(data["agent"], Value::Null);
    assert_eq!(issues(&data["claims"]), ["o/r#1", "o/r#3", "o/due#2"]);
    assert_eq!(data["other_claims"], 0);
    assert_eq!(data["next_steps"], json!([]));
    // Each claim still carries its own agent's last gate.
    assert_eq!(data["claims"][0]["last_gate"]["verdict"], "blocked");
    assert_eq!(data["claims"][1]["last_gate"], Value::Null);
}

#[test]
fn status_on_an_empty_database_needs_no_gh_and_sends_nothing() {
    let fixture = Fixture::new("status-empty");
    // A broken gh path would fail any command that builds the gateway.
    fixture.ok(&["config", "set", "gh_path", "/nonexistent/gh"]);
    let envelope = fixture.json(&["--agent", "a1", "status"]);
    assert_eq!(
        envelope["data"],
        json!({
            "agent": "a1",
            "claims": [],
            "other_claims": 0,
            "policy_due": [],
            "shortlisted": [],
            "shortlisted_hidden": {"closed": 0, "claimed": 0, "not_indexed": 0, "excluded": 0},
            "tracked": [],
            "good_repos": [],
            "next_steps": [],
        })
    );
    assert_eq!(envelope["meta"]["reminders"], json!([]));

    let output = fixture.ok(&["--ndjson", "--agent", "a1", "status"]);
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let ndjson: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(ndjson["data"], envelope["data"]);

    let human = stdout(&fixture.ok(&["--agent", "a1", "status"]));
    assert!(human.contains("No live claims"), "{human}");
}

#[test]
fn expiring_soon_is_under_a_quarter_of_the_configured_lease() {
    let fixture = Fixture::new("status-lease");
    fixture.ok(&["config", "set", "claim_lease", "4h"]);
    {
        let mut store = fixture.store();
        let now = Utc::now();
        claim(&mut store, "o/r#1", "a1", now, TimeDelta::minutes(50));
        claim(&mut store, "o/r#2", "a1", now, TimeDelta::minutes(70));
    }
    let data = fixture.json(&["--agent", "a1", "status"])["data"].clone();
    assert_eq!(issues(&data["claims"]), ["o/r#1", "o/r#2"]);
    assert_eq!(data["claims"][0]["expiring_soon"], true);
    assert_eq!(data["claims"][1]["expiring_soon"], false);
    assert_eq!(
        data["next_steps"],
        json!(["lease on o/r#1 ends in 49m: run claim renew"])
    );
}

#[test]
fn status_human_output_lists_claims_and_next_steps() {
    let fixture = seed();
    let human = stdout(&fixture.ok(&["--agent", "a1", "status"]));
    assert!(human.contains("o/r#1  a1  until "), "{human}");
    assert!(human.contains("expiring soon"), "{human}");
    assert!(human.contains("last gate pr blocked"), "{human}");
    assert!(
        human.contains("1 live claim(s) held by other agents"),
        "{human}"
    );
    assert!(
        human.contains("- lease on o/r#1 ends in 3h: run claim renew"),
        "{human}"
    );
}

#[test]
fn an_unusable_config_falls_back_to_defaults_with_a_warning() {
    let fixture = Fixture::new("status-bad-config");
    fs::write(fixture.root.join("config.toml"), "claim_lease = [[[\n").unwrap();
    {
        let mut store = fixture.store();
        // 10h left: expiring soon under the default 48h lease.
        claim(&mut store, "o/r#1", "a1", Utc::now(), TimeDelta::hours(10));
    }
    let envelope = fixture.json(&["--agent", "a1", "status"]);
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains("configuration unusable"), "{warning}");
    assert!(warning.contains("claim_lease"), "{warning}");
    assert_eq!(envelope["data"]["claims"][0]["expiring_soon"], true);
}

#[test]
fn a_submitted_claim_is_listed_with_its_renew_step() {
    let fixture = Fixture::new("status-submitted");
    {
        let mut store = fixture.store();
        let now = Utc::now();
        let issue = "o/r#1".parse().unwrap();
        let agent = "a1".parse().unwrap();
        claim(&mut store, "o/r#1", "a1", now, TimeDelta::hours(30));
        store
            .submit_claim(
                &issue,
                &agent,
                now,
                now + TimeDelta::minutes(90),
                "https://github.com/o/r/pull/2",
            )
            .unwrap()
            .unwrap();
    }
    let data = fixture.json(&["--agent", "a1", "status"])["data"].clone();
    let claim = &data["claims"][0];
    assert_eq!(claim["status"], "submitted");
    assert_eq!(claim["pr_url"], "https://github.com/o/r/pull/2");
    assert_eq!(claim["expiring_soon"], true);
    assert_eq!(
        data["next_steps"],
        json!(["lease on o/r#1 ends in 1h: run claim renew"])
    );
}

#[test]
fn error_and_reasonless_blocked_gates_get_plain_steps() {
    let fixture = Fixture::new("status-gate-steps");
    {
        let mut store = fixture.store();
        let now = Utc::now();
        claim(&mut store, "o/r#1", "a1", now, TimeDelta::hours(40));
        claim(&mut store, "o/r#2", "a1", now, TimeDelta::hours(41));
        let mut failed = gate("start", "o/r#1", "a1", "error", json!([]));
        failed.error = Some("network unavailable".into());
        store.log_gate(&failed).unwrap();
        store
            .log_gate(&gate("pr", "o/r#2", "a1", "blocked", json!([])))
            .unwrap();
    }
    let data = fixture.json(&["--agent", "a1", "status"])["data"].clone();
    assert_eq!(data["claims"][0]["last_gate"]["verdict"], "error");
    assert_eq!(
        data["claims"][0]["last_gate"]["error"],
        "network unavailable"
    );
    assert_eq!(data["claims"][1]["last_gate"]["reasons"], json!([]));
    assert!(data["claims"][1]["last_gate"].get("error").is_none());
    assert_eq!(
        data["next_steps"],
        json!([
            "last gate start on o/r#1 returned error; details in gate log",
            "last gate pr on o/r#2 was blocked; details in gate log",
        ])
    );
}

#[test]
fn an_unreadable_gate_row_degrades_to_null_with_a_warning() {
    let fixture = Fixture::new("status-bad-gate");
    {
        let mut store = fixture.store();
        let now = Utc::now();
        claim(&mut store, "o/r#1", "a1", now, TimeDelta::hours(40));
        claim(&mut store, "o/r#2", "a1", now, TimeDelta::hours(41));
        store
            .log_gate(&gate("start", "o/r#2", "a1", "pass", json!([])))
            .unwrap();
    }
    let conn = rusqlite::Connection::open(fixture.root.join("scout.db")).unwrap();
    // a1's newest row on o/r#1 has corrupt reasons; another agent's newer
    // row on o/r#2 has a corrupt agent id and is never read.
    conn.execute(
        "INSERT INTO gate_log (kind, issue_ref, agent_id, verdict, reasons_json, snapshot_json, as_of)
         VALUES ('pr', 'o/r#1', 'a1', 'blocked', 'not json', '{}', 0),
                ('pr', 'o/r#2', 'not an agent!', 'blocked', 'not json', '{}', 0)",
        [],
    )
    .unwrap();
    drop(conn);

    let envelope = fixture.json(&["--agent", "a1", "status"]);
    let data = &envelope["data"];
    assert_eq!(issues(&data["claims"]), ["o/r#1", "o/r#2"]);
    assert_eq!(data["claims"][0]["last_gate"], Value::Null);
    assert_eq!(data["claims"][1]["last_gate"]["verdict"], "pass");
    assert_eq!(data["next_steps"], json!([]));
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.contains("o/r#1") && warning.contains("gate log"),
        "{warning}"
    );
}
