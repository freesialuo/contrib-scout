//! `issue mark --from <FILE|->`: a whole triage pass of NDJSON marks in one
//! all-or-nothing transaction. Offline, from a seeded database: zero requests.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::issue_marks::{
    IssueMark, IssueMarkAction, IssueMarkFilter, IssueVerdict, SkipReason,
};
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
        json!({ "written": 3, "marks": [], "kept": [], "replaced": [] }),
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

// --- lost updates: a batch never replaces another agent's mark it cannot have seen ---

/// NDJSON marking `refs` with `verdict` (skip lines carry a reason).
fn batch_of(refs: &[&str], verdict: &str, note: &str) -> String {
    refs.iter()
        .map(|reference| {
            let mut line = json!({ "ref": reference, "verdict": verdict, "note": note });
            if verdict == "skip" {
                line["reason"] = json!("other");
            }
            format!("{line}\n")
        })
        .collect()
}

impl Fixture {
    /// `issue mark --from` as `agent`, with `extra` flags; the envelope.
    fn batch(&self, agent: &str, input: &str, extra: &[&str]) -> Value {
        let mut args = vec!["--json", "--agent", agent, "issue", "mark", "--from", "-"];
        args.extend_from_slice(extra);
        let output = self.run_stdin(&args, input);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        envelopes(&output).remove(0)
    }

    /// The stored mark's `(marked_by, note)` of each ref.
    fn authors(&self, refs: &[&str]) -> Vec<(String, String)> {
        let store = self.store();
        refs.iter()
            .map(|reference| {
                let mark = store
                    .issue_mark(&reference.parse().unwrap())
                    .unwrap()
                    .unwrap_or_else(|| panic!("{reference} has no mark"));
                (mark.marked_by.as_str().to_owned(), mark.note)
            })
            .collect()
    }

    fn history_len(&self, reference: &str) -> usize {
        self.store()
            .issue_mark_history(&reference.parse().unwrap())
            .unwrap()
            .len()
    }
}

const THREE: [&str; 3] = ["o/r#1", "o/r#2", "o/r#3"];

fn warnings(envelope: &Value) -> Vec<String> {
    envelope["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_batch_keeps_another_agents_live_marks_and_says_so() {
    let fixture = Fixture::new("batch-keep-others");
    let k = fixture.batch("agent-k", &batch_of(&THREE, "shortlist", "k read it"), &[]);
    assert_eq!(k["data"]["written"], 3, "{k}");

    let j = fixture.batch("agent-j", &batch_of(&THREE, "skip", "j read it"), &[]);
    let data = &j["data"];
    assert_eq!(data["written"], 0, "{j}");
    assert_eq!(data["marks"], json!([]), "{j}");
    assert_eq!(data["replaced"], json!([]), "{j}");
    let kept = data["kept"].as_array().unwrap();
    assert_eq!(kept.len(), 3, "{j}");
    for (i, entry) in kept.iter().enumerate() {
        assert_eq!(entry["line"], i + 1, "{entry}");
        assert_eq!(entry["issue"], THREE[i], "{entry}");
        let existing = &entry["existing"];
        assert_eq!(existing["marked_by"], "agent-k", "{entry}");
        assert_eq!(existing["verdict"], "shortlist", "{entry}");
        assert_eq!(existing["note"], "k read it", "{entry}");
        assert_eq!(existing["active"], true, "{entry}");
        assert!(existing["marked_at"].is_string(), "{entry}");
    }
    assert_eq!(
        warnings(&j)
            .iter()
            .filter(|w| w.starts_with("3 lines not written: another agent"))
            .count(),
        1,
        "{j}"
    );
    // k's marks are untouched, and j added no history row.
    for (by, note) in fixture.authors(&THREE) {
        assert_eq!((by.as_str(), note.as_str()), ("agent-k", "k read it"));
    }
    for reference in THREE {
        assert_eq!(fixture.history_len(reference), 1, "{reference}");
    }

    // A mixed batch writes the free lines and keeps the rest.
    let input = batch_of(&["o/r#2", "o/r#9"], "skip", "j again");
    let mixed = fixture.batch("agent-j", &input, &[]);
    assert_eq!(mixed["data"]["written"], 1, "{mixed}");
    assert_eq!(mixed["data"]["marks"][0]["issue"], "o/r#9", "{mixed}");
    assert_eq!(mixed["data"]["kept"][0]["line"], 1, "{mixed}");
    let human = fixture.run_stdin(
        &["--agent", "agent-j", "issue", "mark", "--from", "-"],
        &input,
    );
    assert!(human.status.success(), "{human:?}");
    // Said once, as a warning on stderr, in the singular.
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l
                .starts_with("Warning: 1 line not written: another agent holds a live mark on it;"))
            .count(),
        1,
        "{human:?}"
    );
    assert!(!stdout(&human).contains("not written"), "{human:?}");
}

#[test]
fn if_unchanged_since_replaces_only_marks_older_than_the_read() {
    let fixture = Fixture::new("batch-unchanged-since");
    let k = fixture.batch("agent-k", &batch_of(&THREE, "shortlist", "k read it"), &[]);
    let marked_at: DateTime<Utc> = k["data"]["marks"][0]["marked_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // j read before k marked: k's marks are newer than the read, so kept.
    let before = (marked_at - TimeDelta::seconds(60)).to_rfc3339();
    let j = fixture.batch(
        "agent-j",
        &batch_of(&THREE, "skip", "j read it"),
        &["--if-unchanged-since", &before],
    );
    assert_eq!(j["data"]["written"], 0, "{j}");
    assert_eq!(j["data"]["kept"].as_array().unwrap().len(), 3, "{j}");
    assert!(
        warnings(&j).contains(
            &"3 lines not written: another agent marked them after your read; see data.kept"
                .to_owned()
        ),
        "{j}"
    );
    for (by, _) in fixture.authors(&THREE) {
        assert_eq!(by, "agent-k");
    }

    // Within the one-second margin of k's marks: still kept.
    let near = (marked_at + TimeDelta::seconds(1)).to_rfc3339();
    let j = fixture.batch(
        "agent-j",
        &batch_of(&THREE, "skip", "j read it"),
        &["--if-unchanged-since", &near],
    );
    assert_eq!(j["data"]["written"], 0, "{j}");

    // j read well after k marked (k's marks were in its inbox): replaced, and listed.
    let after = (marked_at + TimeDelta::seconds(2)).to_rfc3339();
    let j = fixture.batch(
        "agent-j",
        &batch_of(&THREE, "skip", "j re-triaged"),
        &["--if-unchanged-since", &after],
    );
    let data = &j["data"];
    assert_eq!(data["written"], 3, "{j}");
    assert_eq!(data["kept"], json!([]), "{j}");
    let replaced = data["replaced"].as_array().unwrap();
    assert_eq!(replaced.len(), 3, "{j}");
    for (i, entry) in replaced.iter().enumerate() {
        assert_eq!(entry["issue"], THREE[i], "{entry}");
        assert_eq!(entry["previous"]["marked_by"], "agent-k", "{entry}");
        assert_eq!(entry["previous"]["note"], "k read it", "{entry}");
    }
    assert!(
        warnings(&j).iter().all(|w| !w.contains("not written")),
        "{j}"
    );
    for (by, note) in fixture.authors(&THREE) {
        assert_eq!((by.as_str(), note.as_str()), ("agent-j", "j re-triaged"));
    }
    for reference in THREE {
        assert_eq!(
            fixture.history_len(reference),
            2,
            "history kept: {reference}"
        );
    }
}

#[test]
fn own_and_expired_marks_are_always_replaced() {
    let fixture = Fixture::new("batch-own-expired");
    fixture.batch("agent-j", &batch_of(&["o/r#1"], "shortlist", "mine"), &[]);
    let now = Utc::now();
    fixture
        .store()
        .put_issue_mark(&IssueMark {
            issue: "o/r#2".parse().unwrap(),
            verdict: IssueVerdict::Skip,
            reason: Some(SkipReason::Other),
            note: "k's old mark".into(),
            seen_updated_at: None,
            seen_comments: None,
            marked_by: "agent-k".parse().unwrap(),
            marked_at: now - TimeDelta::days(10),
            expires_at: Some(now - TimeDelta::days(1)),
        })
        .unwrap();
    let j = fixture.batch(
        "agent-j",
        &batch_of(&["o/r#1", "o/r#2"], "skip", "re-read"),
        &[],
    );
    let data = &j["data"];
    assert_eq!(data["written"], 2, "{j}");
    assert_eq!(data["kept"], json!([]), "{j}");
    let replaced = data["replaced"].as_array().unwrap();
    assert_eq!(replaced[0]["previous"]["marked_by"], "agent-j", "{j}");
    assert_eq!(replaced[0]["previous"]["active"], true, "{j}");
    assert_eq!(replaced[1]["previous"]["marked_by"], "agent-k", "{j}");
    assert_eq!(replaced[1]["previous"]["active"], false, "{j}");
    assert!(warnings(&j).is_empty(), "{j}");
}

#[test]
fn a_single_mark_overwrites_and_reports_what_it_replaced() {
    let fixture = Fixture::new("single-replaced");
    let single = |agent: &str, note: &str| {
        let output = fixture.run(&[
            "--json",
            "--agent",
            agent,
            "issue",
            "mark",
            "o/r#1",
            "--verdict",
            "shortlist",
            "--note",
            note,
        ]);
        assert!(output.status.success(), "{output:?}");
        envelopes(&output).remove(0)
    };
    let first = single("agent-k", "k first");
    assert_eq!(first["data"]["replaced"], Value::Null, "{first}");
    assert!(warnings(&first).is_empty(), "{first}");

    let own = single("agent-k", "k again");
    assert_eq!(own["data"]["replaced"]["note"], "k first", "{own}");
    assert!(warnings(&own).is_empty(), "own mark: {own}");

    let other = single("agent-j", "j disagrees");
    let replaced = &other["data"]["replaced"];
    assert_eq!(replaced["marked_by"], "agent-k", "{other}");
    assert_eq!(replaced["verdict"], "shortlist", "{other}");
    assert_eq!(replaced["note"], "k again", "{other}");
    assert_eq!(replaced["active"], true, "{other}");
    let warnings = warnings(&other);
    assert_eq!(warnings.len(), 1, "{other}");
    assert!(
        warnings[0]
            .starts_with("replaced the live mark shortlist: \"k again\" by agent-k on o/r#1"),
        "{warnings:?}"
    );
    assert_eq!(fixture.authors(&["o/r#1"])[0].0, "agent-j");
}

#[test]
fn concurrent_batches_lose_no_mark() {
    let fixture = Fixture::new("batch-concurrent");
    let refs: Vec<String> = (1..=40).map(|n| format!("o/r#{n}")).collect();
    let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
    let spawn = |agent: &str| {
        let mut child = fixture
            .command(&["--json", "--agent", agent, "issue", "mark", "--from", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = batch_of(&refs, "skip", &format!("{agent} read it"));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child
    };
    // Create the database first so both writers open an existing one.
    fixture.store();
    let children = [spawn("agent-j"), spawn("agent-k")];
    let outputs: Vec<Output> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    let mut written_by: Vec<(String, String)> = Vec::new();
    let (mut written, mut kept) = (0, 0);
    for (agent, output) in ["agent-j", "agent-k"].iter().zip(&outputs) {
        assert!(output.status.success(), "{output:?}");
        let envelope = envelopes(output).remove(0);
        written += envelope["data"]["written"].as_u64().unwrap();
        kept += envelope["data"]["kept"].as_array().unwrap().len();
        for mark in envelope["data"]["marks"].as_array().unwrap() {
            written_by.push((
                mark["issue"].as_str().unwrap().to_owned(),
                (*agent).to_owned(),
            ));
        }
    }
    // Every issue was written exactly once, by whichever batch got there
    // first; the other batch kept that mark instead of overwriting it.
    assert_eq!(written, 40);
    assert_eq!(kept, 40);
    written_by.sort();
    let mut stored: Vec<(String, String)> = refs
        .iter()
        .zip(fixture.authors(&refs))
        .map(|(reference, (by, _))| ((*reference).to_owned(), by))
        .collect();
    stored.sort();
    assert_eq!(stored, written_by);
    for reference in &refs {
        assert_eq!(fixture.history_len(reference), 1, "{reference}");
    }
}

#[test]
fn if_unchanged_since_needs_from_and_an_rfc3339_time() {
    let fixture = Fixture::new("batch-since-usage");
    let single = fixture.run(&[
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
        "--if-unchanged-since",
        "2026-12-01T00:00:00Z",
    ]);
    assert_eq!(single.status.code(), Some(2), "{single:?}");
    let path = fixture.file(VALID);
    let bad = fixture.run(&[
        "--json",
        "--agent",
        "a1",
        "issue",
        "mark",
        "--from",
        &path,
        "--if-unchanged-since",
        "yesterday",
    ]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    assert_eq!(fixture.mark_count(), 0);
}

#[test]
fn a_writer_that_started_before_the_read_but_committed_after_it_is_kept() {
    let fixture = Fixture::new("batch-slow-writer");
    fixture.store();
    // agent-k starts first and blocks on stdin before writing anything.
    let mut k = fixture
        .command(&[
            "--json", "--agent", "agent-k", "issue", "mark", "--from", "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // More than a second later (so in a later whole second than agent-k's
    // start), agent-j reads the inbox.
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let inbox = fixture.run(&["--json", "--agent", "agent-j", "issue", "inbox"]);
    assert!(inbox.status.success(), "{inbox:?}");
    let as_of = envelopes(&inbox)[0]["meta"]["as_of"]
        .as_str()
        .unwrap()
        .to_owned();
    // Only now does agent-k commit its mark.
    k.stdin
        .take()
        .unwrap()
        .write_all(batch_of(&["o/r#1"], "skip", "K verdict").as_bytes())
        .unwrap();
    let k = k.wait_with_output().unwrap();
    assert!(k.status.success(), "{k:?}");
    let k = envelopes(&k).remove(0);
    let marked_at: DateTime<Utc> = k["data"]["marks"][0]["marked_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let read_at: DateTime<Utc> = as_of.parse().unwrap();
    assert!(
        marked_at >= read_at,
        "stamped at commit: {marked_at} vs {as_of}"
    );

    // agent-j's batch, guarded by its read, must not replace it.
    let j = fixture.batch(
        "agent-j",
        &batch_of(&["o/r#1"], "shortlist", "J verdict"),
        &["--if-unchanged-since", &as_of],
    );
    assert_eq!(j["data"]["written"], 0, "{j}");
    assert_eq!(
        j["data"]["kept"][0]["existing"]["marked_by"], "agent-k",
        "{j}"
    );
    assert_eq!(
        warnings(&j),
        ["1 line not written: another agent marked it after your read; see data.kept"],
        "{j}"
    );
    assert_eq!(
        fixture.authors(&["o/r#1"]),
        [("agent-k".to_owned(), "K verdict".to_owned())]
    );
    // The history row has the same commit time as the mark.
    let history = fixture
        .store()
        .issue_mark_history(&"o/r#1".parse().unwrap())
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].at.timestamp(), marked_at.timestamp());
}
