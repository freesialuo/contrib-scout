//! `issue inbox` and the `candidates` triage field / `--triage` filter (LI-018),
//! end to end over a seeded store; zero requests.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::issue_marks::{IssueMark, IssueVerdict, SkipReason};
use contrib_scout_core::models::{Evidence, IssueRow, IssueState, PolicyMark, PolicyScope, Stance};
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
        json!({"new": 3, "changed": 2, "shortlisted": 1, "skipped": 1}),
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
        json!({"new": 1, "changed": 0, "shortlisted": 0, "skipped": 0})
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
