//! `policy list` and `cache prune --gate-log-older-than` / `cache stats` gate-log counts.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::models::GateReport;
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

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        assert!(output.status.success(), "{args:?}: {output:?}");
        let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
        assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
        envelope
    }

    fn human(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        stdout(&output)
    }

    fn set(&self, target: &str, stance: &str, note: &str) {
        self.json(&[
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
            note,
        ]);
    }

    fn db(&self) -> PathBuf {
        self.root.join("scout.db")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn usage_envelope(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(output).trim()).unwrap();
    assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
    assert_eq!(envelope["data"], Value::Null, "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage", "{envelope}");
    assert_eq!(envelope["error"]["exit_code"], 2, "{envelope}");
    envelope
}

fn targets(envelope: &Value) -> Vec<String> {
    envelope["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| mark["target"]["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn policy_list_with_no_marks() {
    let fixture = Fixture::new("policy-list-empty");
    let envelope = fixture.json(&["--offline", "policy", "list"]);
    assert_eq!(envelope["data"], json!([]));
    assert_eq!(envelope["meta"]["requests"], 0);
    let human = fixture.human(&["--offline", "policy", "list"]);
    assert!(human.contains("No policy marks stored."), "{human}");
    let human = fixture.human(&["policy", "list", "--stance", "bans", "--due"]);
    assert!(human.contains("No policy marks match."), "{human}");

    let help = fixture.human(&["policy", "list", "--help"]);
    assert!(
        help.contains("--stance") && help.contains("--due"),
        "{help}"
    );
    let help = fixture.human(&["cache", "prune", "--help"]);
    assert!(help.contains("--gate-log-older-than"), "{help}");
}

#[test]
fn policy_list_shows_repo_and_org_marks_sorted_by_target() {
    let fixture = Fixture::new("policy-list-all");
    fixture.set("zeta/repo", "welcomes", "Zeta welcomes AI");
    fixture.set("acme/widget", "bans", "No AI PRs");
    fixture.set("acme", "allows", "Org allows AI");
    fixture.set("Beta/thing", "none_found", "Nothing found");

    let envelope = fixture.json(&["--offline", "policy", "list"]);
    assert_eq!(envelope["meta"]["requests"], 0);
    assert_eq!(
        targets(&envelope),
        ["acme", "acme/widget", "Beta/thing", "zeta/repo"]
    );
    let marks = envelope["data"].as_array().unwrap();
    let org = &marks[0];
    assert_eq!(org["target"], json!({"kind": "org", "name": "acme"}));
    assert_eq!(org["kind"], "org");
    assert_eq!(org["stance"], "allows");
    assert_eq!(org["note"], "Org allows AI");
    assert_eq!(org["marked_by"], "agent-a");
    assert!(org["marked_at"].is_string(), "{org}");
    assert!(org["expires_at"].is_string(), "{org}");
    assert_eq!(org["review_due"], false);
    // The full mark is there too, as in `policy due`.
    assert_eq!(org["evidence"][0]["url"], "https://example.org/ai-policy");
    let repo = &marks[1];
    assert_eq!(repo["kind"], "repo");
    assert_eq!(repo["stance"], "bans");

    let human = fixture.human(&["--offline", "policy", "list"]);
    let lines: Vec<&str> = human.lines().collect();
    assert!(
        lines[0].starts_with("org acme: Allows AI — \"Org allows AI\""),
        "{human}"
    );
    assert!(lines[1].starts_with("repo acme/widget: Bans AI"), "{human}");
    assert!(human.contains("4 mark(s)."), "{human}");

    // NDJSON: one envelope per mark.
    let output = fixture.run(&["--ndjson", "policy", "list"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output).lines().count(), 4);
}

/// One `policy_marks` row this version cannot read (damaged, or written by a
/// newer version) no longer fails `policy list`: the readable marks are
/// listed, the unreadable one is named in a warning, and the result is
/// partial. A gate on that repository still fails closed.
#[test]
fn policy_list_skips_an_unreadable_mark_and_gates_still_fail_closed() {
    let fixture = Fixture::new("policy-list-unreadable");
    // Any request would go to a missing `gh` and fail.
    fs::write(
        fixture.root.join("config.toml"),
        "gh_path = '/nonexistent/contrib-scout-test/gh'\n",
    )
    .unwrap();
    fixture.set("acme/widget", "allows", "Fine");
    fixture.set("bad/repo", "bans", "Broken later");
    fixture.set("zeta", "restricts", "Org rules");
    rusqlite::Connection::open(fixture.db())
        .unwrap()
        .execute(
            "UPDATE policy_marks SET scope_json = 'not json' WHERE target = 'bad/repo'",
            [],
        )
        .unwrap();

    let envelope = fixture.json(&["--offline", "policy", "list"]);
    assert_eq!(targets(&envelope), ["acme/widget", "zeta"], "{envelope}");
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{envelope}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.starts_with("the policy mark on bad/repo cannot be read, so it is not listed (stored policy mark bad/repo scope")
            && warning.contains("contrib-scout policy set bad/repo"),
        "{warning}"
    );
    // Filters apply to the readable marks only.
    let bans = fixture.json(&["--offline", "policy", "list", "--stance", "bans"]);
    assert_eq!(bans["data"], json!([]), "{bans}");
    assert_eq!(bans["meta"]["warnings"].as_array().unwrap().len(), 1);
    let output = fixture.run(&["policy", "list"]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Partial results")
            && stderr.contains("Warning: the policy mark on bad/repo"),
        "{stderr}"
    );

    // Decisions read the mark strictly and fail closed: exit 1, no pass.
    let gate = fixture.run(&["--json", "--agent", "a1", "gate", "start", "bad/repo#1"]);
    assert_eq!(gate.status.code(), Some(1), "{gate:?}");
    let envelope: Value = serde_json::from_str(stdout(&gate).trim()).unwrap();
    assert_eq!(envelope["data"], Value::Null, "{envelope}");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("stored policy mark bad/repo scope"),
        "{envelope}"
    );
}

/// A skipped row whose target `policy set` cannot name (not text, or not a
/// repository or organization) is reported without suggesting that command.
#[test]
fn policy_list_names_no_set_command_for_an_unreadable_target() {
    let fixture = Fixture::new("policy-list-unreadable-target");
    fixture.set("acme/widget", "allows", "Fine");
    fixture.set("odd/blob", "bans", "Target becomes a blob");
    fixture.set("odd/text", "bans", "Target becomes free text");
    let db = rusqlite::Connection::open(fixture.db()).unwrap();
    db.execute(
        "UPDATE policy_marks SET target = X'FF' WHERE target = 'odd/blob'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE policy_marks SET target = 'not a target' WHERE target = 'odd/text'",
        [],
    )
    .unwrap();

    let envelope = fixture.json(&["--offline", "policy", "list"]);
    assert_eq!(targets(&envelope), ["acme/widget"], "{envelope}");
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    let warnings: Vec<&str> = envelope["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 2, "{envelope}");
    for warning in &warnings {
        assert!(
            !warning.contains("contrib-scout policy set")
                && !warning.contains("(unreadable target)")
                && warning.ends_with("; `policy set` cannot name that target to record it again"),
            "{warning}"
        );
    }
    assert!(
        warnings.iter().any(|w| w
            .starts_with("a policy mark whose stored target \"not a target\" is not a repository or organization cannot be read, so it is not listed (")),
        "{warnings:#?}"
    );
    assert!(
        warnings.iter().any(|w| w.starts_with(
            "a policy mark whose stored target is not text cannot be read, so it is not listed ("
        )),
        "{warnings:#?}"
    );
}

#[test]
fn policy_list_filters_by_stance() {
    let fixture = Fixture::new("policy-list-stance");
    fixture.set("a/one", "bans", "one");
    fixture.set("b/two", "allows", "two");
    fixture.set("c", "bans", "three");
    fixture.set("d/four", "welcomes", "four");

    let bans = fixture.json(&["policy", "list", "--stance", "bans"]);
    assert_eq!(targets(&bans), ["a/one", "c"]);
    // The same lenient-case, `-` for `_` parser `policy set` uses.
    let repeated = fixture.json(&[
        "policy", "list", "--stance", "Allows", "--stance", "welcomes",
    ]);
    assert_eq!(targets(&repeated), ["b/two", "d/four"]);
    let none = fixture.json(&["policy", "list", "--stance", "none-found"]);
    assert_eq!(none["data"], json!([]));
}

#[test]
fn policy_list_rejects_an_unknown_stance() {
    let fixture = Fixture::new("policy-list-bad-stance");
    let output = fixture.run(&["--json", "policy", "list", "--stance", "maybe"]);
    usage_envelope(&output);
    let output = fixture.run(&["policy", "list", "--stance", "maybe"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("welcomes"), "{stderr}");
}

#[test]
fn policy_list_due_matches_policy_due() {
    let fixture = Fixture::new("policy-list-due");
    let output = fixture.run(&["config", "set", "mark_ttl_bans", "0s"]);
    assert!(output.status.success(), "{output:?}");
    fixture.set("old/repo", "bans", "Expired red note");
    fixture.set("new/repo", "allows", "Still fresh");
    fixture.set("acme", "bans", "Org expired");
    // A note stored before notes were limited to one line of text.
    rusqlite::Connection::open(fixture.db())
        .unwrap()
        .execute(
            "UPDATE policy_marks SET note = ?1 WHERE target = 'old/repo'",
            ["Expired \u{1b}[31mred\u{1b}[0m note\n- [x] forged line"],
        )
        .unwrap();

    let all = fixture.json(&["--offline", "policy", "list"]);
    let flags: Vec<(String, bool)> = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["target"]["name"].as_str().unwrap().to_owned(),
                m["review_due"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("acme".to_owned(), true),
            ("new/repo".to_owned(), false),
            ("old/repo".to_owned(), true),
        ]
    );

    let due = fixture.json(&["--offline", "policy", "list", "--due"]);
    assert_eq!(targets(&due), ["acme", "old/repo"]);
    assert_eq!(due["meta"]["requests"], 0);
    let combined = fixture.json(&["policy", "list", "--due", "--stance", "allows"]);
    assert_eq!(combined["data"], json!([]));

    // `policy due` still lists the same marks, with the same per-mark object.
    let classic = fixture.json(&["--offline", "policy", "due"]);
    let mut classic_targets = targets(&classic);
    classic_targets.sort();
    assert_eq!(classic_targets, ["acme", "old/repo"]);
    for mark in classic["data"].as_array().unwrap() {
        assert_eq!(mark["review_due"], true, "{mark}");
        let name = mark["target"]["name"].as_str().unwrap();
        let listed = due["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["target"]["name"] == name)
            .unwrap();
        assert_eq!(mark, listed);
    }
    assert_eq!(classic["meta"]["reminders"][0]["repo"], "old/repo");
    assert_eq!(classic["meta"]["reminders"][0]["review_due"], true);

    // Human lines are sanitised like every other human line, and a stored
    // line break is folded: the note cannot start a line of its own.
    let human = fixture.human(&["policy", "list", "--due"]);
    assert!(!human.contains('\u{1b}'), "{human:?}");
    assert!(human.contains("red"), "{human}");
    assert!(human.contains("note - [x] forged line"), "{human}");
    assert!(!human.lines().any(|l| l.starts_with("- [x]")), "{human}");
    assert!(human.contains("(now)"), "{human}");
    assert!(human.contains("2 mark(s)."), "{human}");
}

fn gate_report(issue: &str, age: TimeDelta) -> GateReport {
    serde_json::from_value(json!({
        "kind": "pr",
        "issue": issue,
        "agent": "agent-a",
        "verdict": "blocked",
        "raw": {},
        "as_of": Utc::now() - age,
    }))
    .unwrap()
}

#[test]
fn cache_prune_gate_log_only_with_the_flag() {
    let fixture = Fixture::new("prune-gate-log");
    // Create the database through the CLI, then log gates as `gate` would.
    fixture.json(&["cache", "stats"]);
    {
        let mut store = Store::open(fixture.db()).unwrap();
        store
            .log_gate(&gate_report("o/r#1", TimeDelta::days(100)))
            .unwrap();
        store
            .log_gate(&gate_report("o/r#2", TimeDelta::days(40)))
            .unwrap();
        store
            .log_gate(&gate_report("o/r#3", TimeDelta::days(1)))
            .unwrap();
    }

    let stats = fixture.json(&["cache", "stats"]);
    assert_eq!(stats["data"]["rows"]["gate_log"], 3);
    assert_eq!(stats["data"]["gate_log"]["rows"], 3);
    assert!(
        stats["data"]["gate_log"]["bytes"].as_u64().unwrap() > 0,
        "{stats}"
    );
    let human = fixture.human(&["cache", "stats"]);
    assert!(human.contains("Gate log"), "{human}");

    // Without the flag the gate log is untouched, as before.
    let pruned = fixture.json(&["cache", "prune", "--older-than", "1d"]);
    assert!(
        pruned["data"]["deleted"].get("gate_log").is_none(),
        "{pruned}"
    );
    assert_eq!(pruned["data"]["gate_log_cutoff"], Value::Null);
    let stats = fixture.json(&["cache", "stats"]);
    assert_eq!(stats["data"]["gate_log"]["rows"], 3);

    let pruned = fixture.json(&["cache", "prune", "--gate-log-older-than", "30d"]);
    assert_eq!(pruned["data"]["deleted"]["gate_log"], 2, "{pruned}");
    assert!(pruned["data"]["gate_log_cutoff"].is_string(), "{pruned}");
    assert_eq!(pruned["data"]["total"].as_u64().unwrap(), 2, "{pruned}");
    let stats = fixture.json(&["cache", "stats"]);
    assert_eq!(stats["data"]["gate_log"]["rows"], 1);
    let left = Store::open(fixture.db())
        .unwrap()
        .gate_reports(None)
        .unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].issue.to_string(), "o/r#3");

    let human = fixture.human(&["cache", "prune", "--gate-log-older-than", "0s"]);
    assert!(human.contains("gate_log"), "{human}");
    assert_eq!(
        fixture.json(&["cache", "stats"])["data"]["gate_log"]["rows"],
        0
    );
}

#[test]
fn cache_prune_gate_log_age_overflow_is_a_usage_error() {
    let fixture = Fixture::new("prune-gate-log-overflow");
    for age in ["100000000d", "99999999999999999d", "soon"] {
        let output = fixture.run(&["--json", "cache", "prune", "--gate-log-older-than", age]);
        assert_ne!(output.status.code(), Some(101), "{age}: {output:?}");
        usage_envelope(&output);
    }
}

#[test]
fn policy_set_warns_about_shadowed_rules_unmatched_labels_and_contradictions() {
    use contrib_scout_core::models::{IssueRow, IssueState};
    let fixture = Fixture::new("policy-set-warnings");
    let set = |args: &[&str]| {
        let mut all = vec!["--offline", "--agent", "agent-a", "policy", "set"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--evidence", "https://example.org/ai-policy", "--note", "n"]);
        fixture.json(&all)
    };
    let org = set(&[
        "acme",
        "--stance",
        "restricts",
        "--forbid-label",
        "good first issue",
        "--require",
        "disclose_in_pr",
    ]);
    // Nothing of acme is indexed yet: the labels cannot be checked, and the
    // notice says so (rather than staying silent).
    assert_eq!(
        org["meta"]["warnings"],
        json!(["cannot check --forbid-label: no indexed issues of acme's repositories; run `contrib-scout sync acme/REPO` for the repositories it covers (a later `policy set` checks the labels against them)"]),
        "{org}"
    );
    let now = Utc::now();
    Store::open(fixture.db())
        .unwrap()
        .save_issues(&[(
            IssueRow {
                issue: "acme/widget#1".parse().unwrap(),
                title: "t".into(),
                state: IssueState::Open,
                labels: vec!["🌱 good first issue".into()],
                assignees: Vec::new(),
                comments: 0,
                created_at: None,
                updated_at: now,
                fetched_at: now,
            },
            json!({}),
        )])
        .unwrap();

    let envelope = set(&[
        "acme/widget",
        "--stance",
        "bans",
        "--scope",
        "code=allowed",
        "--forbid-label",
        "good first issue",
    ]);
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
    // Warnings never block: the mark is recorded as given.
    assert_eq!(envelope["data"]["mark"]["stance"], "bans", "{envelope}");
    assert_eq!(
        envelope["data"]["mark"]["scope"]["forbidden_labels"],
        json!(["good first issue"])
    );
    let warnings: Vec<&str> = envelope["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 3, "{warnings:#?}");
    assert!(
        warnings[0].starts_with("this repository mark overrides the org mark on acme (restricts)")
            && warnings[0].contains("requirement disclose_in_pr"),
        "{warnings:#?}"
    );
    assert!(
        warnings[1].starts_with("--forbid-label `good first issue` matches no label")
            && warnings[1].contains("`🌱 good first issue`"),
        "{warnings:#?}"
    );
    assert!(
        warnings[2].starts_with("stance bans together with scope code=allowed"),
        "{warnings:#?}"
    );
    let output = fixture.run(&[
        "--offline",
        "--agent",
        "agent-a",
        "policy",
        "set",
        "acme/widget",
        "--stance",
        "none_found",
        "--require",
        "disclose_in_pr",
        "--evidence",
        "https://example.org/ai-policy",
        "--note",
        "n",
    ]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout(&output).contains("Recorded mark on acme/widget."),
        "{output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stance none_found together with"),
        "{stderr}"
    );
}

#[test]
fn policy_set_warnings_that_cannot_be_checked_never_block() {
    let fixture = Fixture::new("policy-set-warnings-unreadable");
    fixture.set("acme", "restricts", "Org rules");
    // An org mark this version cannot read (a newer or damaged row).
    rusqlite::Connection::open(fixture.db())
        .unwrap()
        .execute(
            "UPDATE policy_marks SET scope_json = '{\"forbidden_labels\":\"x\"}' WHERE target = 'acme'",
            [],
        )
        .unwrap();
    let envelope = fixture.json(&[
        "--offline",
        "--agent",
        "agent-a",
        "policy",
        "set",
        "acme/widget",
        "--stance",
        "allows",
        "--evidence",
        "https://example.org/ai-policy",
        "--note",
        "Repo",
    ]);
    assert_eq!(envelope["data"]["mark"]["stance"], "allows", "{envelope}");
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{envelope}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("could not check the org mark on acme: "),
        "{envelope}"
    );
    // The repository mark was written.
    let written: i64 = rusqlite::Connection::open(fixture.db())
        .unwrap()
        .query_row(
            "SELECT count(*) FROM policy_marks WHERE target = 'acme/widget'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(written, 1);
}

#[test]
fn policy_confirm_refuses_external_evidence_with_its_own_hint() {
    let fixture = Fixture::new("policy-confirm-external");
    fixture.set("acme/widget", "bans", "Banned per the project book");
    let output = fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "policy",
        "confirm",
        "acme/widget",
    ]);
    let envelope = usage_envelope(&output);
    let error = &envelope["error"];
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("its external evidence cannot be re-read (https://example.org/ai-policy)")
            && message.contains("re-read it and record the mark again with `policy set`"),
        "{envelope}"
    );
    let hint = error["hint"].as_str().unwrap();
    assert!(
        hint.starts_with("external evidence (a URL outside the repository) cannot be re-read")
            && !hint.contains("fix the arguments"),
        "{envelope}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("hint: {hint}")), "{stderr}");
}
