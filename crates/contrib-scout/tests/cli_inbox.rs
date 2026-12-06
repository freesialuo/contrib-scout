//! `issue inbox` and the `candidates` triage field / `--triage` filter (LI-018),
//! end to end over a seeded store; zero requests.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::issue_marks::{IssueMark, IssueVerdict, SkipReason};
use contrib_scout_core::models::{
    Evidence, IssueRow, IssueState, PolicyMark, PolicyScope, RepoProfile, Stance,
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
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn envelope(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(output).trim()).unwrap();
    assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
    assert_eq!(envelope["meta"]["requests"], 0, "zero requests: {envelope}");
    envelope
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

fn sorted(mut refs: Vec<String>) -> Vec<String> {
    refs.sort();
    refs
}

fn row(issue: &str, created_days_ago: i64, updated_days_ago: i64) -> (IssueRow, Value) {
    let now = Utc::now();
    (
        IssueRow {
            issue: issue.parse().unwrap(),
            title: format!("title of {issue}"),
            state: IssueState::Open,
            labels: vec!["good first issue".into()],
            assignees: Vec::new(),
            comments: 1,
            created_at: Some(now - TimeDelta::days(created_days_ago)),
            updated_at: now - TimeDelta::days(updated_days_ago),
            fetched_at: now,
        },
        json!({}),
    )
}

fn policy(target: &str, stance: Stance, forbidden: &[&str]) -> PolicyMark {
    let now = Utc::now();
    let note = format!("{stance:?} policy");
    PolicyMark {
        target: target.parse().unwrap(),
        stance,
        scope: PolicyScope {
            forbidden_labels: forbidden.iter().map(|l| (*l).to_owned()).collect(),
            ..PolicyScope::default()
        },
        requirements: Vec::new(),
        evidence: vec![Evidence {
            path: "CONTRIBUTING.md".into(),
            lines: None,
            url: format!("https://github.com/{target}/blob/abc/CONTRIBUTING.md"),
            excerpt: "policy".into(),
        }],
        note,
        marked_by: "agent-a".parse().unwrap(),
        marked_at: now,
        expires_at: now + TimeDelta::days(30),
    }
}

/// Puts a mark whose snapshot matches `row` unless `changed`, expiring at `expires_at`.
fn mark(
    store: &mut Store,
    row: &IssueRow,
    verdict: IssueVerdict,
    changed: bool,
    expires_at: Option<DateTime<Utc>>,
) {
    let now = Utc::now();
    store
        .put_issue_mark(&IssueMark {
            issue: row.issue.clone(),
            verdict,
            reason: (verdict == IssueVerdict::Skip).then_some(SkipReason::TooLarge),
            note: format!("{verdict} note"),
            seen_updated_at: Some(row.updated_at),
            seen_comments: Some(if changed {
                row.comments - 1
            } else {
                row.comments
            }),
            marked_by: "agent-m".parse().unwrap(),
            marked_at: now - TimeDelta::days(10),
            expires_at,
        })
        .unwrap();
}

/// One issue per set or counter:
/// - new: a/one#1 (created 5d ago), a/one#5 (expired skip, 3d), c/three#10 (1d);
/// - changed: a/one#4 (shortlist, updated 2d ago), a/one#9 (skip, updated 1d ago);
/// - shortlisted: a/one#3; skipped: a/one#2;
/// - excluded: a/one#6 assigned, b/ban#7 Bans repo, d/four#12 forbidden label,
///   a/one#8 claimed by agent-b.
fn seeded(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let mut assigned = row("a/one#6", 2, 2);
    assigned.0.assignees = vec!["someone".into()];
    let mut forbidden = row("d/four#12", 2, 2);
    forbidden.0.labels.push("no-ai".into());
    let rows = vec![
        row("a/one#1", 5, 5),
        row("a/one#2", 9, 9),
        row("a/one#3", 9, 9),
        row("a/one#4", 9, 2),
        row("a/one#5", 3, 3),
        assigned,
        row("b/ban#7", 2, 2),
        row("a/one#8", 2, 2),
        row("a/one#9", 9, 1),
        row("c/three#10", 1, 1),
        forbidden,
    ];
    store.save_issues(&rows).unwrap();
    let get = |issue: &str| {
        rows.iter()
            .find(|(r, _)| r.issue.to_string() == issue)
            .unwrap()
            .0
            .clone()
    };
    let now = Utc::now();
    mark(&mut store, &get("a/one#2"), IssueVerdict::Skip, false, None);
    mark(
        &mut store,
        &get("a/one#3"),
        IssueVerdict::Shortlist,
        false,
        None,
    );
    mark(
        &mut store,
        &get("a/one#4"),
        IssueVerdict::Shortlist,
        true,
        None,
    );
    let expired = Some(now - TimeDelta::days(1));
    mark(
        &mut store,
        &get("a/one#5"),
        IssueVerdict::Skip,
        false,
        expired,
    );
    mark(&mut store, &get("a/one#9"), IssueVerdict::Skip, true, None);
    store.put_mark(&policy("b/ban", Stance::Bans, &[])).unwrap();
    store
        .put_mark(&policy("d/four", Stance::Restricts, &["no-ai"]))
        .unwrap();
    store
        .claim_issue(
            &"a/one#8".parse().unwrap(),
            &"agent-b".parse().unwrap(),
            now,
            now + TimeDelta::hours(1),
            None,
        )
        .unwrap();
    fixture
}

#[test]
fn inbox_puts_each_issue_in_exactly_one_set_or_counter() {
    let fixture = seeded("inbox-sets");
    let envelope = envelope(&fixture.run(&["--json", "--agent", "agent-a", "issue", "inbox"]));
    let data = &envelope["data"];
    // Newest first by created_at; changed by updated_at.
    assert_eq!(
        refs(data, "new"),
        ["c/three#10", "a/one#5", "a/one#1"],
        "{data}"
    );
    assert_eq!(refs(data, "changed"), ["a/one#9", "a/one#4"], "{data}");
    assert_eq!(
        data["counts"],
        json!({"new": 3, "changed": 2, "shortlisted": 1, "skipped": 1, "repo_skipped": 0}),
        "{data}"
    );
    for (counter, n) in [
        ("excluded_assigned", 1),
        ("excluded_marked", 1),
        ("excluded_forbidden_label", 1),
        ("excluded_claimed", 1),
    ] {
        assert_eq!(data[counter], n, "{counter}: {data}");
    }

    // Entries carry the triage; changed ones also the old mark.
    for entry in data["new"].as_array().unwrap() {
        assert_eq!(entry["triage"], "new", "{entry}");
        assert!(entry.get("mark").is_none(), "{entry}");
        assert!(entry["issue"]["title"].is_string(), "{entry}");
    }
    let changed = &data["changed"][1];
    assert_eq!(changed["triage"], "changed", "{changed}");
    assert_eq!(changed["mark"]["verdict"], "shortlist", "{changed}");
    assert_eq!(changed["mark"]["note"], "shortlist note", "{changed}");
    assert_eq!(changed["mark"]["marked_by"], "agent-m", "{changed}");
    assert!(changed["mark"]["marked_at"].is_string(), "{changed}");
    assert_eq!(changed["mark"]["changed_since_mark"], true, "{changed}");
    assert_eq!(data["changed"][0]["mark"]["reason"], "too_large");

    // Without an agent id every claim hides its issue, as in `candidates`.
    let anonymous = self::envelope(&fixture.run(&["--json", "issue", "inbox"]));
    assert_eq!(anonymous["data"]["excluded_claimed"], 1);
}

#[test]
fn inbox_scopes_to_repos_and_limits_lists_not_counts() {
    let fixture = seeded("inbox-scope");
    let three = envelope(&fixture.run(&["--json", "issue", "inbox", "--repo", "c/three"]));
    assert_eq!(refs(&three["data"], "new"), ["c/three#10"]);
    assert_eq!(refs(&three["data"], "changed"), Vec::<String>::new());
    assert_eq!(
        three["data"]["counts"],
        json!({"new": 1, "changed": 0, "shortlisted": 0, "skipped": 0, "repo_skipped": 0})
    );
    assert_eq!(three["data"]["excluded_claimed"], 0);

    let two = envelope(&fixture.run(&[
        "--json", "issue", "inbox", "--repo", "c/three", "--repo", "b/ban",
    ]));
    assert_eq!(refs(&two["data"], "new"), ["c/three#10"]);
    assert_eq!(two["data"]["excluded_marked"], 1);

    let limited = envelope(&fixture.run(&["--json", "issue", "inbox", "--limit", "1"]));
    assert_eq!(refs(&limited["data"], "new"), ["c/three#10"]);
    assert_eq!(refs(&limited["data"], "changed"), ["a/one#9"]);
    assert_eq!(limited["data"]["counts"]["new"], 3);
    assert_eq!(limited["data"]["counts"]["changed"], 2);
}

#[test]
fn inbox_human_and_ndjson_output() {
    let fixture = seeded("inbox-output");
    let output = fixture.run(&["--agent", "agent-a", "issue", "inbox"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let human = stdout(&output);
    assert!(human.contains("New (not triaged): 3"), "{human}");
    assert!(human.contains("Changed since marked: 2"), "{human}");
    let new_at = human.find("New (not triaged)").unwrap();
    let changed_at = human.find("Changed since marked").unwrap();
    assert!(new_at < changed_at, "{human}");
    assert!(human[new_at..changed_at].contains("c/three#10"), "{human}");
    assert!(human[changed_at..].contains("a/one#4"), "{human}");
    assert!(human[changed_at..].contains("shortlist note"), "{human}");
    assert!(
        !human.contains("a/one#3 "),
        "shortlisted are not listed: {human}"
    );

    let output = fixture.run(&["--ndjson", "--agent", "agent-a", "issue", "inbox"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 6, "3 new + 2 changed + summary: {lines:?}");
    let triage: Vec<&str> = lines[..5]
        .iter()
        .map(|l| l["data"]["triage"].as_str().unwrap())
        .collect();
    assert_eq!(triage, ["new", "new", "new", "changed", "changed"]);
    let summary = &lines[5]["data"];
    assert_eq!(summary["new"], json!([]));
    assert_eq!(summary["changed"], json!([]));
    assert_eq!(summary["counts"]["new"], 3);
    assert_eq!(summary["excluded_claimed"], 1);
    for line in &lines {
        assert_eq!(line["meta"]["requests"], 0, "{line}");
    }
}

#[test]
fn candidates_carry_triage_and_filter_on_it() {
    let fixture = seeded("cand-triage");
    let all = envelope(&fixture.run(&["--json", "--agent", "agent-a", "candidates"]));
    let triage: Vec<(String, String)> = all["data"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["issue"]["issue"].as_str().unwrap().to_owned(),
                c["triage"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let mut triage = triage;
    triage.sort();
    let expected: Vec<(String, String)> = [
        ("a/one#1", "new"),
        ("a/one#3", "shortlisted"),
        ("a/one#4", "changed"),
        ("a/one#5", "new"),
        ("c/three#10", "new"),
    ]
    .iter()
    .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
    .collect();
    assert_eq!(triage, expected);

    let pool = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "candidates",
        "--triage",
        "shortlisted",
    ]));
    assert_eq!(refs(&pool["data"], "candidates"), ["a/one#3"]);

    let todo = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "candidates",
        "--triage",
        "new",
        "--triage",
        "changed",
    ]));
    assert_eq!(
        sorted(refs(&todo["data"], "candidates")),
        ["a/one#1", "a/one#4", "a/one#5", "c/three#10"]
    );

    // With --include-marked a skip mark shows as `skipped`, a changed one as `changed`.
    let marked = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "candidates",
        "--include-marked",
        "--triage",
        "skipped",
        "--triage",
        "changed",
    ]));
    assert_eq!(
        sorted(refs(&marked["data"], "candidates")),
        ["a/one#2", "a/one#4", "a/one#9"]
    );

    let bad = fixture.run(&["candidates", "--triage", "bogus"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
}

/// A mark with no snapshot, as `issue mark` writes before the issue is indexed.
fn unindexed_mark(store: &mut Store, issue: &str, verdict: IssueVerdict, marked_days_ago: i64) {
    store
        .put_issue_mark(&IssueMark {
            issue: issue.parse().unwrap(),
            verdict,
            reason: (verdict == IssueVerdict::Skip).then_some(SkipReason::TooLarge),
            note: "marked before indexing".into(),
            seen_updated_at: None,
            seen_comments: None,
            marked_by: "agent-m".parse().unwrap(),
            marked_at: Utc::now() - TimeDelta::days(marked_days_ago),
            expires_at: None,
        })
        .unwrap();
}

/// The entries of `list` keyed by the string at `path` (an issue ref).
fn by_ref<'a>(list: &'a Value, path: &[&str]) -> Vec<(String, &'a Value)> {
    list.as_array()
        .unwrap_or_else(|| panic!("{list}"))
        .iter()
        .map(|entry| {
            let mut at = entry;
            for key in path {
                at = &at[*key];
            }
            (at.as_str().unwrap().to_owned(), entry)
        })
        .collect()
}

fn changed_of(list: &[(String, &Value)], issue: &str) -> Value {
    list.iter()
        .find(|(r, _)| r == issue)
        .unwrap_or_else(|| panic!("{issue} not listed"))
        .1["changed_since_mark"]
        .clone()
}

#[test]
fn a_mark_made_before_indexing_is_changed_everywhere_once_the_issue_is_updated() {
    let fixture = Fixture::new("pre-index-mark");
    // The mark is written first, so it has no snapshot.
    let marked = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-m",
        "issue",
        "mark",
        "o/r#1",
        "--verdict",
        "shortlist",
        "--note",
        "marked before indexing",
    ]));
    assert_eq!(marked["data"]["mark"]["seen_updated_at"], Value::Null);
    let mut store = fixture.store();
    // Moved five days back, then indexed as updated two days ago.
    unindexed_mark(&mut store, "o/r#1", IssueVerdict::Shortlist, 5);
    // Control: indexed as last updated before it was marked.
    unindexed_mark(&mut store, "o/r#2", IssueVerdict::Shortlist, 5);
    store
        .save_issues(&[row("o/r#1", 9, 2), row("o/r#2", 9, 7)])
        .unwrap();

    let inbox = envelope(&fixture.run(&["--json", "--agent", "agent-a", "issue", "inbox"]));
    assert_eq!(refs(&inbox["data"], "changed"), ["o/r#1"], "{inbox}");
    assert_eq!(
        inbox["data"]["counts"],
        json!({"new": 0, "changed": 1, "shortlisted": 1, "skipped": 0, "repo_skipped": 0})
    );
    assert_eq!(
        inbox["data"]["changed"][0]["mark"]["changed_since_mark"],
        true
    );

    let changed = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "candidates",
        "--triage",
        "changed",
    ]));
    assert_eq!(refs(&changed["data"], "candidates"), ["o/r#1"]);
    let pool = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "candidates",
        "--triage",
        "shortlisted",
    ]));
    assert_eq!(refs(&pool["data"], "candidates"), ["o/r#2"]);

    let marks = envelope(&fixture.run(&["--json", "issue", "marks"]));
    let marks = by_ref(&marks["data"], &["mark", "issue"]);
    assert_eq!(changed_of(&marks, "o/r#1"), true);
    assert_eq!(changed_of(&marks, "o/r#2"), false);

    let status = envelope(&fixture.run(&["--json", "--agent", "agent-a", "status"]));
    let shortlisted = by_ref(&status["data"]["shortlisted"], &["mark", "issue"]);
    assert_eq!(changed_of(&shortlisted, "o/r#1"), true, "{status}");
    assert_eq!(changed_of(&shortlisted, "o/r#2"), false, "{status}");
}

/// Shortlist marks on: o/r#1 open; o/r#2 closed; o/r#3 open, claimed by
/// agent-b; o/r#4 not indexed; o/r#5 open, assigned; o/r#6 open, claimed by
/// agent-a.
fn shortlist_states(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let mut closed = row("o/r#2", 9, 9);
    closed.0.state = IssueState::Closed;
    let mut assigned = row("o/r#5", 9, 9);
    assigned.0.assignees = vec!["someone".into()];
    let rows = vec![
        row("o/r#1", 9, 9),
        closed,
        row("o/r#3", 9, 9),
        assigned,
        row("o/r#6", 9, 9),
    ];
    store.save_issues(&rows).unwrap();
    for (issue, _) in &rows {
        mark(&mut store, issue, IssueVerdict::Shortlist, false, None);
    }
    unindexed_mark(&mut store, "o/r#4", IssueVerdict::Shortlist, 1);
    let now = Utc::now();
    for (issue, agent) in [("o/r#3", "agent-b"), ("o/r#6", "agent-a")] {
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

#[test]
fn issue_marks_carry_the_indexed_issue_state() {
    let fixture = shortlist_states("mark-state");
    let marks = envelope(&fixture.run(&["--json", "issue", "marks"]));
    let mut states: Vec<(String, String)> = by_ref(&marks["data"], &["mark", "issue"])
        .into_iter()
        .map(|(issue, entry)| (issue, entry["issue_state"].as_str().unwrap().to_owned()))
        .collect();
    states.sort();
    let expected: Vec<(String, String)> = [
        ("o/r#1", "open"),
        ("o/r#2", "closed"),
        ("o/r#3", "open"),
        ("o/r#4", "unknown"),
        ("o/r#5", "open"),
        ("o/r#6", "open"),
    ]
    .iter()
    .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
    .collect();
    assert_eq!(states, expected);
}

#[test]
fn status_shortlisted_lists_what_candidates_lists_and_counts_the_rest() {
    let fixture = shortlist_states("status-shortlist");
    let status = envelope(&fixture.run(&["--json", "--agent", "agent-a", "status"]));
    let data = &status["data"];
    let listed: Vec<String> = by_ref(&data["shortlisted"], &["mark", "issue"])
        .into_iter()
        .map(|(issue, _)| issue)
        .collect();
    let pool = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-a",
        "candidates",
        "--triage",
        "shortlisted",
    ]));
    assert_eq!(sorted(listed.clone()), ["o/r#1", "o/r#6"], "{data}");
    assert_eq!(sorted(listed), sorted(refs(&pool["data"], "candidates")));
    for entry in data["shortlisted"].as_array().unwrap() {
        assert_eq!(entry["issue_state"], "open", "{entry}");
    }
    assert_eq!(
        data["shortlisted_hidden"],
        json!({"closed": 1, "claimed": 1, "not_indexed": 1, "excluded": 1}),
        "{data}"
    );
    let steps = data["next_steps"].as_array().unwrap();
    assert!(
        steps.iter().any(|s| s
            .as_str()
            .unwrap()
            .starts_with("1 shortlisted issue(s) closed")),
        "{steps:?}"
    );

    // Without an agent id every claim hides its issue, as in `candidates`.
    let anonymous = envelope(&fixture.run(&["--json", "status"]));
    let listed: Vec<String> = by_ref(&anonymous["data"]["shortlisted"], &["mark", "issue"])
        .into_iter()
        .map(|(issue, _)| issue)
        .collect();
    assert_eq!(listed, ["o/r#1"]);
    assert_eq!(anonymous["data"]["shortlisted_hidden"]["claimed"], 2);
}

#[test]
fn inbox_and_candidates_entries_carry_a_body_excerpt_from_the_index() {
    let fixture = Fixture::new("body-excerpt");
    let mut store = fixture.store();
    let long = format!("  First line\n\n\tsecond   line {}", "é".repeat(700));
    let (with_body, _) = row("o/r#1", 2, 2);
    let (no_body, _) = row("o/r#2", 3, 3);
    let (null_body, _) = row("o/r#3", 4, 4);
    store
        .save_issues(&[
            (with_body, json!({ "body": long })),
            (no_body, json!({})),
            (null_body, json!({ "body": null })),
        ])
        .unwrap();

    let inbox = envelope(&fixture.run(&["--json", "issue", "inbox"]));
    let new = by_ref(&inbox["data"]["new"], &["issue", "issue"]);
    assert_eq!(new[0].0, "o/r#1");
    let excerpt = new[0].1["body_excerpt"].as_str().unwrap();
    assert!(
        excerpt.starts_with("First line second line éé"),
        "{excerpt}"
    );
    assert!(excerpt.ends_with('…'), "{excerpt}");
    assert_eq!(excerpt.chars().count(), 601, "{excerpt}");
    assert_eq!(new[0].1["issue"]["comments"], 1);
    assert_eq!(new[1].1["body_excerpt"], Value::Null, "{}", new[1].1);
    assert_eq!(new[2].1["body_excerpt"], Value::Null, "{}", new[2].1);

    let candidates = envelope(&fixture.run(&["--json", "candidates"]));
    let listed = by_ref(&candidates["data"]["candidates"], &["issue", "issue"]);
    let first = listed.iter().find(|(r, _)| r == "o/r#1").unwrap().1;
    assert_eq!(first["body_excerpt"].as_str(), Some(excerpt));
}

// --- --spread ---

/// o/r#1..#6 new (#1 created most recently); o/r#7..#9 changed since their
/// marks (#7 updated most recently).
fn spread_fixture(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let new: Vec<_> = (1..=6).map(|n| row(&format!("o/r#{n}"), n, n)).collect();
    let changed: Vec<_> = (7..=9)
        .map(|n| row(&format!("o/r#{n}"), 20, n - 6))
        .collect();
    store.save_issues(&new).unwrap();
    store.save_issues(&changed).unwrap();
    for (issue, _) in &changed {
        mark(&mut store, issue, IssueVerdict::Skip, true, None);
    }
    fixture
}

fn inbox(fixture: &Fixture, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    full.extend_from_slice(&["issue", "inbox"]);
    envelope(&fixture.run(&full))
}

#[test]
fn spread_orders_by_a_fixed_hash_of_agent_and_issue() {
    let fixture = spread_fixture("inbox-spread");
    let spread = |agent: &str| {
        envelope(&fixture.run(&["--json", "--agent", agent, "issue", "inbox", "--spread"]))
    };
    let a = spread("agent-a");
    assert_eq!(a["data"]["order"], "agent_hash", "{a}");
    // Pinned: the order must never drift between versions.
    assert_eq!(
        refs(&a["data"], "new"),
        ["o/r#3", "o/r#2", "o/r#4", "o/r#1", "o/r#6", "o/r#5"]
    );
    assert_eq!(refs(&a["data"], "changed"), ["o/r#9", "o/r#8", "o/r#7"]);
    assert_eq!(
        a["data"]["counts"],
        json!({"new": 6, "changed": 3, "shortlisted": 0, "skipped": 0, "repo_skipped": 0})
    );
    // The same agent gets the same order again, whatever the id's case.
    assert_eq!(spread("agent-a")["data"], a["data"]);
    assert_eq!(spread("AGENT-A")["data"]["new"], a["data"]["new"]);
    // Another agent starts elsewhere.
    assert_eq!(
        refs(&spread("agent-b")["data"], "new"),
        ["o/r#5", "o/r#2", "o/r#1", "o/r#4", "o/r#6", "o/r#3"]
    );
    // --limit cuts the spread order.
    let limited = envelope(&fixture.run(&[
        "--json", "--agent", "agent-a", "issue", "inbox", "--spread", "--limit", "2",
    ]));
    assert_eq!(refs(&limited["data"], "new"), ["o/r#3", "o/r#2"]);
    assert_eq!(limited["data"]["counts"]["new"], 6);
}

#[test]
fn the_default_order_is_unchanged_and_says_newest() {
    let fixture = spread_fixture("inbox-default-order");
    let data = &inbox(&fixture, &["--agent", "agent-a"])["data"];
    assert_eq!(data["order"], "newest", "{data}");
    assert_eq!(
        refs(data, "new"),
        ["o/r#1", "o/r#2", "o/r#3", "o/r#4", "o/r#5", "o/r#6"]
    );
    assert_eq!(refs(data, "changed"), ["o/r#7", "o/r#8", "o/r#9"]);
}

#[test]
fn spread_needs_an_agent_id() {
    let fixture = spread_fixture("inbox-spread-usage");
    let output = fixture.run(&["--json", "issue", "inbox", "--spread"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(envelope["error"]["code"], "usage", "{envelope}");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--agent"),
        "{envelope}"
    );
}

#[test]
fn two_agents_spreading_over_800_issues_barely_overlap() {
    let fixture = Fixture::new("inbox-spread-800");
    let rows: Vec<_> = (1..=800)
        .map(|n| row(&format!("starship/starship#{n}"), n % 300, n % 300))
        .collect();
    fixture.store().save_issues(&rows).unwrap();
    let top = |agent: &str, spread: bool| {
        let mut args = vec![
            "--json", "--agent", agent, "issue", "inbox", "--limit", "50",
        ];
        if spread {
            args.push("--spread");
        }
        let envelope = envelope(&fixture.run(&args));
        assert_eq!(envelope["data"]["counts"]["new"], 800);
        refs(&envelope["data"], "new")
    };
    let overlap = |a: &[String], b: &[String]| a.iter().filter(|r| b.contains(r)).count();
    // Without --spread both read the same 50.
    assert_eq!(overlap(&top("agent-j", false), &top("agent-k", false)), 50);
    let j = top("agent-j", true);
    let k = top("agent-k", true);
    assert_eq!(j.len(), 50);
    assert!(overlap(&j, &k) < 15, "overlap {}", overlap(&j, &k));
    assert_eq!(top("agent-j", true), j, "same agent, same order");
}

// --- --lang ---

fn profile(repo: &str, language: Option<&str>) -> RepoProfile {
    let now = Utc::now();
    RepoProfile {
        repo: repo.parse().unwrap(),
        description: None,
        archived: false,
        fork: false,
        license: None,
        default_branch: Some("main".into()),
        language: language.map(str::to_owned),
        topics: Vec::new(),
        stars: 1,
        pushed_at: Some(now),
        fetched_at: now,
        activity: None,
    }
}

#[test]
fn inbox_lang_keeps_only_repositories_with_that_primary_language() {
    let fixture = Fixture::new("inbox-lang");
    let mut store = fixture.store();
    store
        .save_issues(&[
            row("a/rusty#1", 1, 1),
            row("b/snake#2", 2, 2),
            row("c/none#3", 3, 3),
        ])
        .unwrap();
    store
        .save_repo(&profile("a/rusty", Some("Rust")), &json!({}), None)
        .unwrap();
    store
        .save_repo(&profile("b/snake", Some("Python")), &json!({}), None)
        .unwrap();
    let all = inbox(&fixture, &[]);
    assert_eq!(all["data"]["counts"]["new"], 3);
    for lang in ["rust", "RUST", " Rust "] {
        let rust = envelope(&fixture.run(&["--json", "issue", "inbox", "--lang", lang]));
        assert_eq!(refs(&rust["data"], "new"), ["a/rusty#1"], "{lang}");
        assert_eq!(
            rust["data"]["counts"],
            json!({"new": 1, "changed": 0, "shortlisted": 0, "skipped": 0, "repo_skipped": 0}),
            "{lang}"
        );
    }
    let go = envelope(&fixture.run(&["--json", "issue", "inbox", "--lang", "go"]));
    assert_eq!(go["data"]["counts"]["new"], 0);
}

// --- the excerpt fact ---

#[test]
fn inbox_names_rows_whose_body_was_never_indexed() {
    let fixture = Fixture::new("inbox-excerpts");
    let mut store = fixture.store();
    let (with_body, _) = row("o/r#1", 1, 1);
    let (blank, _) = row("o/r#2", 2, 2);
    let (old_a, _) = row("o/r#3", 3, 3);
    let (old_b, _) = row("p/q#4", 4, 4);
    let (old_c, _) = row("p/q#5", 5, 5);
    store
        .save_issues(&[
            (with_body, json!({ "body": "Steps to reproduce" })),
            (blank, json!({ "body": null })),
            // Indexed before excerpts existed: neither key.
            (old_a, json!({})),
            (old_b, json!({})),
            (old_c, json!({})),
        ])
        .unwrap();

    let envelope = inbox(&fixture, &[]);
    let data = &envelope["data"];
    let new = by_ref(&data["new"], &["issue", "issue"]);
    let indexed: Vec<(String, bool)> = new
        .iter()
        .map(|(r, entry)| (r.clone(), entry["body_indexed"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        indexed,
        [
            ("o/r#1".to_owned(), true),
            ("o/r#2".to_owned(), true),
            ("o/r#3".to_owned(), false),
            ("p/q#4".to_owned(), false),
            ("p/q#5".to_owned(), false),
        ]
    );
    assert_eq!(
        data["excerpts_not_indexed"],
        json!([{"repo": "o/r", "issues": 1}, {"repo": "p/q", "issues": 2}]),
        "{data}"
    );
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert!(
        warnings.contains(&json!(
            "2 open issues of p/q have no indexed body; `contrib-scout sync --full p/q` \
             re-lists them (about 1 request per 100 open issues and PRs)"
        )),
        "{warnings:?}"
    );
    assert!(
        warnings.contains(&json!(
            "1 open issue of o/r has no indexed body; `contrib-scout sync --full o/r` \
             re-lists it (about 1 request per 100 open issues and PRs)"
        )),
        "singular: {warnings:?}"
    );
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert_eq!(envelope["meta"]["partial"], false, "a fact, not a gap");

    // Fully indexed: nothing to say.
    let scoped = self::envelope(
        &fixture.run(&["--json", "issue", "inbox", "--repo", "o/r", "--limit", "2"]),
    );
    assert_eq!(scoped["data"]["excerpts_not_indexed"][0]["issues"], 1);
    let candidates = self::envelope(&fixture.run(&["--json", "candidates"]));
    let listed = by_ref(&candidates["data"]["candidates"], &["issue", "issue"]);
    let old = listed.iter().find(|(r, _)| r == "p/q#4").unwrap().1;
    assert_eq!(old["body_indexed"], false);
}

// --- one unreadable row ---

/// Corrupts the stored policy mark of `target` the way a newer version could.
fn corrupt_policy(fixture: &Fixture, target: &str) {
    rusqlite::Connection::open(fixture.root.join("scout.db"))
        .unwrap()
        .execute(
            "UPDATE policy_marks SET scope_json = '{\"forbidden_labels\":\"x\"}' WHERE target = ?1",
            [target],
        )
        .unwrap();
}

#[test]
fn inbox_leaves_out_a_repository_whose_policy_mark_is_unreadable() {
    let fixture = Fixture::new("inbox-bad-policy");
    let mut store = fixture.store();
    store
        .save_issues(&[row("a/good#1", 1, 1), row("b/bad#2", 2, 2)])
        .unwrap();
    store
        .put_mark(&policy("b/bad", Stance::Allows, &[]))
        .unwrap();
    corrupt_policy(&fixture, "b/bad");

    let envelope = inbox(&fixture, &["--agent", "agent-a"]);
    let data = &envelope["data"];
    assert_eq!(refs(data, "new"), ["a/good#1"], "{data}");
    assert_eq!(data["counts"]["new"], 1, "in no count: {data}");
    assert_eq!(data["excluded_marked"], 0, "{data}");
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    let warnings: Vec<&str> = envelope["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    let named: Vec<&&str> = warnings
        .iter()
        .filter(|w| w.starts_with("left out every issue of b/bad: its policy mark cannot be read"))
        .collect();
    assert_eq!(named.len(), 1, "{warnings:?}");
    // Never presented as unmarked.
    for reminder in envelope["meta"]["reminders"].as_array().unwrap() {
        assert_ne!(reminder["repo"], "b/bad", "{reminder}");
    }
}

#[test]
fn issue_marks_lists_the_readable_rows_around_an_unreadable_one() {
    let fixture = Fixture::new("marks-bad-row");
    let mut store = fixture.store();
    let rows = [row("o/r#1", 2, 2), row("o/r#2", 2, 2), row("o/r#3", 2, 2)];
    store.save_issues(&rows).unwrap();
    for (issue, _) in &rows {
        mark(&mut store, issue, IssueVerdict::Skip, false, None);
    }
    rusqlite::Connection::open(fixture.root.join("scout.db"))
        .unwrap()
        .execute(
            "UPDATE issue_marks SET verdict = 'maybe' WHERE issue_ref = 'o/r#2'",
            [],
        )
        .unwrap();
    let envelope = envelope(&fixture.run(&["--json", "issue", "marks"]));
    let listed: Vec<String> = by_ref(&envelope["data"], &["mark", "issue"])
        .into_iter()
        .map(|(issue, _)| issue)
        .collect();
    assert_eq!(sorted(listed), ["o/r#1", "o/r#3"], "{envelope}");
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.contains("o/r#2") && warning.contains("maybe"),
        "{warning}"
    );
}

/// a/good#1 and b/bad#2 indexed, each with a skip mark; b/bad's policy mark
/// is unreadable.
fn bad_policy_fixture(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let rows = [row("a/good#1", 1, 1), row("b/bad#2", 2, 2)];
    store.save_issues(&rows).unwrap();
    for (issue, _) in &rows {
        mark(&mut store, issue, IssueVerdict::Skip, false, None);
    }
    store
        .put_mark(&policy("b/bad", Stance::Allows, &[]))
        .unwrap();
    corrupt_policy(&fixture, "b/bad");
    fixture
}

fn warnings_of(envelope: &Value) -> Vec<String> {
    envelope["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn issue_marks_survives_an_unreadable_policy_mark() {
    let fixture = bad_policy_fixture("marks-bad-policy");
    let envelope = envelope(&fixture.run(&["--json", "issue", "marks"]));
    let listed: Vec<String> = by_ref(&envelope["data"], &["mark", "issue"])
        .into_iter()
        .map(|(issue, _)| issue)
        .collect();
    assert_eq!(sorted(listed), ["a/good#1", "b/bad#2"], "{envelope}");
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    let warnings = warnings_of(&envelope);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("no policy reminder for b/bad: its policy mark cannot be read"),
        "{warnings:?}"
    );
    let reminded: Vec<&str> = envelope["meta"]["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["repo"].as_str().unwrap())
        .collect();
    assert_eq!(reminded, ["a/good"], "never shown as unmarked");
}

#[test]
fn a_committed_write_never_fails_on_an_unreadable_policy_reminder() {
    let fixture = bad_policy_fixture("write-bad-policy");
    let single = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-m",
        "issue",
        "mark",
        "b/bad#2",
        "--verdict",
        "shortlist",
        "--note",
        "worth it",
    ]));
    assert_eq!(single["data"]["mark"]["verdict"], "shortlist", "{single}");
    assert_eq!(single["data"]["replaced"]["verdict"], "skip", "{single}");
    assert_eq!(single["meta"]["partial"], true, "{single}");
    assert!(
        warnings_of(&single)
            .iter()
            .any(|w| w.starts_with("the reminders for b/bad#2 cannot be read")),
        "{single}"
    );

    let path = fixture.root.join("marks.ndjson");
    fs::write(
        &path,
        "{\"ref\":\"b/bad#3\",\"verdict\":\"shortlist\",\"note\":\"also\"}\n\
         {\"ref\":\"b/bad#2\",\"verdict\":\"skip\",\"reason\":\"other\",\"note\":\"j\"}\n",
    )
    .unwrap();
    let batch = envelope(&fixture.run(&[
        "--json",
        "--agent",
        "agent-j",
        "issue",
        "mark",
        "--from",
        path.to_str().unwrap(),
    ]));
    let data = &batch["data"];
    assert_eq!(data["written"], 1, "{batch}");
    assert_eq!(data["kept"][0]["issue"], "b/bad#2", "{batch}");
    assert_eq!(batch["meta"]["partial"], true, "{batch}");
    assert!(
        warnings_of(&batch)
            .iter()
            .any(|w| w.starts_with("no policy reminder for b/bad: its policy mark cannot be read")),
        "{batch}"
    );

    let unmark =
        envelope(&fixture.run(&["--json", "--agent", "agent-m", "issue", "unmark", "b/bad#3"]));
    assert_eq!(unmark["data"]["removed"], true, "{unmark}");
}

#[test]
fn inbox_lang_keeps_the_unreadable_policy_warning() {
    let fixture = Fixture::new("inbox-lang-bad-policy");
    let mut store = fixture.store();
    store.save_issues(&[row("b/bad#2", 2, 2)]).unwrap();
    store
        .put_mark(&policy("b/bad", Stance::Allows, &[]))
        .unwrap();
    corrupt_policy(&fixture, "b/bad");
    let envelope = envelope(&fixture.run(&["--json", "issue", "inbox", "--lang", "rust"]));
    assert_eq!(envelope["data"]["counts"]["new"], 0);
    assert_eq!(envelope["meta"]["partial"], true, "{envelope}");
    assert!(
        warnings_of(&envelope)
            .iter()
            .any(|w| w.starts_with("left out every issue of b/bad")),
        "{envelope}"
    );
}

#[test]
fn a_stored_multi_line_note_prints_on_one_line() {
    let fixture = Fixture::new("marks-multi-line-note");
    let mut store = fixture.store();
    let rows = [row("o/r#1", 2, 2)];
    store.save_issues(&rows).unwrap();
    mark(&mut store, &rows[0].0, IssueVerdict::Skip, false, None);
    // A note written before notes were limited to one line.
    rusqlite::Connection::open(fixture.root.join("scout.db"))
        .unwrap()
        .execute(
            "UPDATE issue_marks SET note = 'line one\nline two\r\nline three' \
             WHERE issue_ref = 'o/r#1'",
            [],
        )
        .unwrap();
    let listed = fixture.run(&["issue", "marks"]);
    assert!(listed.status.success(), "{listed:?}");
    let replaced = fixture.run(&[
        "--agent",
        "agent-a",
        "issue",
        "mark",
        "o/r#1",
        "--verdict",
        "shortlist",
        "--note",
        "worth doing",
    ]);
    assert!(replaced.status.success(), "{replaced:?}");
    for output in [&listed, &replaced] {
        let text = format!(
            "{}{}",
            stdout(output),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("line one line two line three"), "{text}");
        assert!(
            !text.lines().any(|line| line.starts_with("line ")),
            "{text}"
        );
    }
}
