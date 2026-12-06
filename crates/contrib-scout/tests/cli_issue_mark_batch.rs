//! `issue mark --from <FILE|->`: a whole triage pass of NDJSON marks in one
//! all-or-nothing transaction. Offline, from a seeded database: zero requests.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::issue_marks::{IssueMarkAction, IssueMarkFilter, IssueVerdict};
use contrib_scout_core::models::{IssueRow, IssueState};
use contrib_scout_core::store::Store;
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Output, Stdio},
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

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contrib-scout"));
        command
            .current_dir(&self.root)
            .env("CONTRIB_SCOUT_CONFIG", self.root.join("config.toml"))
            .env("CONTRIB_SCOUT_DB", self.root.join("scout.db"))
            .env_remove("CONTRIB_SCOUT_AGENT")
            .env("NO_COLOR", "1")
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// Writes `input` to a file in the fixture and returns its path.
    fn file(&self, input: &str) -> String {
        let path = self.root.join("marks.ndjson");
        fs::write(&path, input).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn store(&self) -> Store {
        Store::open(self.root.join("scout.db")).unwrap()
    }

    fn index(&self, issue: &str, updated_at: DateTime<Utc>, comments: u32) {
        let row = IssueRow {
            issue: issue.parse().unwrap(),
            title: format!("title of {issue}"),
            state: IssueState::Open,
            labels: Vec::new(),
            assignees: Vec::new(),
            comments,
            created_at: Some(updated_at - TimeDelta::days(5)),
            updated_at,
            fetched_at: Utc::now(),
        };
        self.store().save_issues(&[(row, json!({}))]).unwrap();
    }

    fn mark_count(&self) -> usize {
        self.store()
            .issue_marks(&IssueMarkFilter::default())
            .unwrap()
            .len()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn envelopes(output: &Output) -> Vec<Value> {
    stdout(output)
        .lines()
        .map(|line| {
            let envelope: Value =
                serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {output:?}"));
            assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
            envelope
        })
        .collect()
}

const VALID: &str = r#"{"ref":"o/r#1","verdict":"skip","reason":"too_large","note":"Needs a redesign."}
{"ref":"https://github.com/o/r/issues/2","verdict":"shortlist","note":"Small, clear fix.","until":"30d"}

{"ref":"o/s#3","verdict":"skip","reason":"duplicate","note":"Same as o/s#1.","until":"2999-01-01"}
"#;

#[test]
fn batch_writes_every_mark_with_history_and_snapshot_and_no_requests() {
    let fixture = Fixture::new("batch-ok");
    let updated = "2026-11-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    fixture.index("o/r#1", updated, 4);
    let path = fixture.file(VALID);

    let output = fixture.run(&["--json", "--agent", "a1", "issue", "mark", "--from", &path]);
    assert!(output.status.success(), "{output:?}");
    let envelopes = envelopes(&output);
    assert_eq!(envelopes.len(), 1, "{output:?}");
    let envelope = &envelopes[0];
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
    let data = &envelope["data"];
    assert_eq!(data["written"], 3, "{envelope}");
    let marks = data["marks"].as_array().unwrap();
    let refs: Vec<&str> = marks.iter().map(|m| m["issue"].as_str().unwrap()).collect();
    assert_eq!(refs, ["o/r#1", "o/r#2", "o/s#3"], "{envelope}");
    assert_eq!(marks[0]["verdict"], "skip");
    assert_eq!(marks[0]["reason"], "too_large");
    assert_eq!(marks[0]["seen_comments"], 4);
    assert_eq!(marks[0]["seen_updated_at"], "2026-11-01T00:00:00Z");
    assert_eq!(marks[0]["marked_by"], "a1");
    assert_eq!(marks[1]["verdict"], "shortlist");
    assert!(marks[1]["reason"].is_null(), "{envelope}");
    assert!(marks[1]["seen_updated_at"].is_null(), "{envelope}");
    assert!(marks[1]["expires_at"].is_string(), "{envelope}");
    assert_eq!(marks[2]["expires_at"], "2999-01-01T00:00:00Z");

    let store = fixture.store();
    let stored = store.issue_marks(&IssueMarkFilter::default()).unwrap();
    assert_eq!(stored.len(), 3);
    let shortlisted = store
        .issue_marks(&IssueMarkFilter {
            verdict: Some(IssueVerdict::Shortlist),
            ..IssueMarkFilter::default()
        })
        .unwrap();
    assert_eq!(shortlisted.len(), 1);
    for issue in ["o/r#1", "o/r#2", "o/s#3"] {
        let history = store.issue_mark_history(&issue.parse().unwrap()).unwrap();
        assert_eq!(history.len(), 1, "{issue}");
        assert_eq!(history[0].action, IssueMarkAction::Mark);
        assert_eq!(history[0].agent.as_str(), "a1");
    }
}

#[test]
fn batch_human_output_counts_verdicts() {
    let fixture = Fixture::new("batch-human");
    let path = fixture.file(VALID);
    let output = fixture.run(&["--agent", "a1", "issue", "mark", "--from", &path]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout(&output).contains("Marked 3 issues (2 skip, 1 shortlist)"),
        "{output:?}"
    );
}

#[test]
fn batch_reads_stdin() {
    let fixture = Fixture::new("batch-stdin");
    let output = fixture.run_stdin(
        &["--json", "--agent", "a1", "issue", "mark", "--from", "-"],
        VALID,
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(envelopes(&output)[0]["data"]["written"], 3);
    assert_eq!(fixture.mark_count(), 3);
}

#[test]
fn batch_ndjson_writes_one_envelope_per_mark_then_a_summary() {
    let fixture = Fixture::new("batch-ndjson");
    let path = fixture.file(VALID);
    let output = fixture.run(&[
        "--ndjson", "--agent", "a1", "issue", "mark", "--from", &path,
    ]);
    assert!(output.status.success(), "{output:?}");
    let envelopes = envelopes(&output);
    assert_eq!(envelopes.len(), 4, "{output:?}");
    assert_eq!(envelopes[0]["data"]["issue"], "o/r#1");
    assert_eq!(envelopes[1]["data"]["issue"], "o/r#2");
    assert_eq!(envelopes[2]["data"]["issue"], "o/s#3");
    assert_eq!(
        envelopes[3]["data"],
        json!({ "written": 3, "marks": [] }),
        "{output:?}"
    );
}

#[test]
fn any_invalid_line_fails_with_line_details_and_writes_nothing() {
    let fixture = Fixture::new("batch-invalid");
    let input = r#"{"ref":"o/r#1","verdict":"skip","reason":"too_large","note":"Fine line."}
{"ref":"o/r#2","verdict":"maybe","note":"Bad verdict."}
{"ref":"not a ref","verdict":"shortlist","note":"Bad ref."}

{"ref":"o/r#4","verdict":"shortlist","note":"   "}
{"ref":"o/r#5","verdict":"skip","reason":"boring","note":"Bad reason."}
not json
{"ref":"o/r#7","verdict":"shortlist","note":"Fine too."}
"#;
    let path = fixture.file(input);
    let output = fixture.run(&["--json", "--agent", "a1", "issue", "mark", "--from", &path]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope = &envelopes(&output)[0];
    let error = &envelope["error"];
    assert_eq!(error["code"], "usage", "{envelope}");
    assert_eq!(error["exit_code"], 2, "{envelope}");
    let lines = error["details"]["lines"].as_array().unwrap();
    let numbers: Vec<u64> = lines.iter().map(|l| l["line"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [2, 3, 5, 6, 7], "{envelope}");
    for line in lines {
        assert!(!line["error"].as_str().unwrap().is_empty(), "{envelope}");
    }
    assert!(
        lines[1]["error"].as_str().unwrap().contains("not a ref"),
        "{envelope}"
    );
    assert_eq!(fixture.mark_count(), 0);
    assert!(fixture
        .store()
        .issue_mark_history(&"o/r#1".parse().unwrap())
        .unwrap()
        .is_empty());
}

#[test]
fn skip_without_reason_and_duplicate_refs_are_invalid() {
    let fixture = Fixture::new("batch-semantic");
    let input = r#"{"ref":"o/r#1","verdict":"skip","note":"No reason."}
{"ref":"o/r#2","verdict":"shortlist","note":"First."}
{"ref":"https://github.com/o/r/issues/2","verdict":"skip","reason":"other","note":"Again."}
"#;
    let path = fixture.file(input);
    let output = fixture.run(&["--json", "--agent", "a1", "issue", "mark", "--from", &path]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope = &envelopes(&output)[0];
    let lines = envelope["error"]["details"]["lines"].as_array().unwrap();
    let numbers: Vec<u64> = lines.iter().map(|l| l["line"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [1, 3], "{envelope}");
    assert_eq!(fixture.mark_count(), 0);
}

#[test]
fn empty_input_is_a_usage_error() {
    let fixture = Fixture::new("batch-empty");
    let output = fixture.run_stdin(
        &["--json", "--agent", "a1", "issue", "mark", "--from", "-"],
        "\n\n",
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(fixture.mark_count(), 0);
}

#[test]
fn from_conflicts_with_ref_and_single_mark_flags() {
    let fixture = Fixture::new("batch-conflicts");
    let path = fixture.file(VALID);
    for extra in [
        vec!["o/r#1"],
        vec!["--verdict", "skip"],
        vec!["--reason", "other"],
        vec!["--note", "x"],
        vec!["--until", "30d"],
    ] {
        let mut args = vec!["--json", "--agent", "a1", "issue", "mark", "--from", &path];
        args.extend(extra.iter().copied());
        let output = fixture.run(&args);
        assert_eq!(output.status.code(), Some(2), "{extra:?}: {output:?}");
        assert_eq!(envelopes(&output)[0]["error"]["code"], "usage");
    }
    assert_eq!(fixture.mark_count(), 0);
}

#[test]
fn single_mark_still_requires_its_arguments() {
    let fixture = Fixture::new("batch-single");
    let missing = fixture.run(&["--agent", "a1", "issue", "mark", "o/r#1", "--note", "x"]);
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    let no_ref = fixture.run(&[
        "--agent",
        "a1",
        "issue",
        "mark",
        "--verdict",
        "shortlist",
        "--note",
        "x",
    ]);
    assert_eq!(no_ref.status.code(), Some(2), "{no_ref:?}");
    let ok = fixture.run(&[
        "--json",
        "--agent",
        "a1",
        "issue",
        "mark",
        "o/r#1",
        "--verdict",
        "shortlist",
        "--note",
        "x",
    ]);
    assert!(ok.status.success(), "{ok:?}");
    let envelope = &envelopes(&ok)[0];
    assert_eq!(envelope["data"]["mark"]["issue"], "o/r#1", "{envelope}");
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
}

#[test]
fn duplicate_refs_compare_case_insensitively_like_the_store() {
    let fixture = Fixture::new("batch-dup-case");
    let input = r#"{"ref":"O/R#2","verdict":"shortlist","note":"a"}
{"ref":"o/r#2","verdict":"skip","reason":"other","note":"b"}
"#;
    let path = fixture.file(input);
    let output = fixture.run(&["--json", "--agent", "rev", "issue", "mark", "--from", &path]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope = &envelopes(&output)[0];
    assert_eq!(envelope["error"]["code"], "usage", "{envelope}");
    let lines = envelope["error"]["details"]["lines"].as_array().unwrap();
    let numbers: Vec<u64> = lines.iter().map(|l| l["line"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [2], "{envelope}");
    assert_eq!(fixture.mark_count(), 0);
    assert!(fixture
        .store()
        .issue_mark_history(&"o/r#2".parse().unwrap())
        .unwrap()
        .is_empty());
}

#[test]
fn out_of_range_issue_number_is_an_invalid_line() {
    let fixture = Fixture::new("batch-number-range");
    let input = r#"{"ref":"o/r#1","verdict":"shortlist","note":"fine"}
{"ref":"o/r#18446744073709551615","verdict":"shortlist","note":"too big"}
"#;
    let path = fixture.file(input);
    let output = fixture.run(&["--json", "--agent", "rev", "issue", "mark", "--from", &path]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope = &envelopes(&output)[0];
    let lines = envelope["error"]["details"]["lines"].as_array().unwrap();
    let numbers: Vec<u64> = lines.iter().map(|l| l["line"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [2], "{envelope}");
    assert_eq!(fixture.mark_count(), 0);
}
