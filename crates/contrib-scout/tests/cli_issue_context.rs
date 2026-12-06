//! `issue show` local coordination context (`claim`, `previous_claim`,
//! `issue_mark_history`) and `issue marks --active` / `--changed`. Offline,
//! from a seeded database: zero requests.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::issue_marks::{mark_issue, IssueVerdict, NewIssueMark};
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

    /// Caches the issue body and an empty timeline, as an earlier online
    /// `issue show` would, so `--offline issue show` succeeds.
    fn cache_issue(&self, issue: &str) {
        let (repo, number) = issue.split_once('#').unwrap();
        let base = format!("/repos/{repo}/issues/{number}");
        let body = json!({
            "number": number.parse::<u64>().unwrap(),
            "title": format!("title of {issue}"),
            "state": "open",
            "labels": [],
            "assignees": [],
            "comments": 0,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-02T00:00:00Z",
            "user": { "login": "reporter" },
            "body": "Something is broken.",
            "html_url": format!("https://github.com/{repo}/issues/{number}"),
        });
        let mut store = self.store();
        let now = Utc::now();
        for (key, body) in [
            (format!("GET {base}"), body.to_string()),
            (format!("GET {base}/timeline?per_page=100"), "[]".to_owned()),
        ] {
            store
                .save_response(
                    &CachedResponse {
                        key,
                        status: 200,
                        etag: None,
                        last_modified: None,
                        headers: Vec::new(),
                        body: body.into_bytes(),
                    },
                    now,
                )
                .unwrap();
        }
    }

    /// Seeds a claim directly, as a passing `gate start` would.
    fn claim(&self, issue: &str, agent: &str, lease: TimeDelta) {
        let now = Utc::now();
        self.store()
            .claim_issue(
                &issue.parse().unwrap(),
                &agent.parse().unwrap(),
                now,
                now + lease,
                Some("fix-branch"),
            )
            .unwrap();
    }

    /// An index row for `issue` updated at `updated_at`.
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

    fn show(&self, agent: Option<&str>, issue: &str) -> Value {
        let mut args = vec!["--json", "--offline"];
        if let Some(agent) = agent {
            args.extend(["--agent", agent]);
        }
        args.extend(["issue", "show", issue]);
        let output = self.run(&args);
        assert!(output.status.success(), "{output:?}");
        json_of(&output)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn json_of(output: &Output) -> Value {
    let envelope: Value =
        serde_json::from_str(stdout(output).trim()).unwrap_or_else(|e| panic!("{e}: {output:?}"));
    assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
    envelope
}

const ISSUE: &str = "o/r#7";
const PR: &str = "https://github.com/o/r/pull/9";

#[test]
fn no_claim_and_no_history() {
    let fixture = Fixture::new("ctx-none");
    fixture.cache_issue(ISSUE);
    let envelope = fixture.show(Some("a1"), ISSUE);
    let data = &envelope["data"];
    assert_eq!(data["issue"]["row"]["issue"], ISSUE, "{envelope}");
    assert!(data["issue_mark"].is_null(), "{envelope}");
    assert!(data["claim"].is_null(), "{envelope}");
    assert!(data["previous_claim"].is_null(), "{envelope}");
    assert_eq!(data["issue_mark_history"], json!([]), "{envelope}");
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");

    let human = stdout(&fixture.run(&["--offline", "--agent", "a1", "issue", "show", ISSUE]));
    assert!(human.lines().any(|l| l == "Claim: none"), "{human}");
    assert!(!human.contains("Previous claim"), "{human}");
    assert!(!human.contains("Mark history"), "{human}");
}

#[test]
fn live_claim_by_other_by_you_and_without_agent() {
    let fixture = Fixture::new("ctx-live");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::hours(2));

    let envelope = fixture.show(Some("a1"), ISSUE);
    let claim = &envelope["data"]["claim"];
    assert_eq!(claim["agent"], "a2", "{envelope}");
    assert_eq!(claim["status"], "active", "{envelope}");
    assert_eq!(claim["branch"], "fix-branch", "{envelope}");
    assert_eq!(claim["held_by_you"], false, "{envelope}");
    let lease: DateTime<Utc> = claim["lease_until"].as_str().unwrap().parse().unwrap();
    assert!(lease > Utc::now() + TimeDelta::minutes(100), "{lease}");
    assert!(claim.get("pr_url").is_none(), "{envelope}");
    assert!(envelope["data"]["previous_claim"].is_null(), "{envelope}");

    let mine = fixture.show(Some("a2"), ISSUE);
    assert_eq!(mine["data"]["claim"]["held_by_you"], true, "{mine}");

    let anonymous = fixture.show(None, ISSUE);
    assert_eq!(anonymous["data"]["claim"]["agent"], "a2", "{anonymous}");
    assert_eq!(
        anonymous["data"]["claim"]["held_by_you"], false,
        "{anonymous}"
    );

    // A submitted claim is still live and carries its PR.
    let submit = fixture.run(&[
        "--json", "--agent", "a2", "claim", "submit", ISSUE, "--pr", PR,
    ]);
    assert!(submit.status.success(), "{submit:?}");
    let envelope = fixture.show(Some("a1"), ISSUE);
    assert_eq!(envelope["data"]["claim"]["status"], "submitted");
    assert_eq!(envelope["data"]["claim"]["pr_url"], PR);

    let human = stdout(&fixture.run(&["--offline", "--agent", "a1", "issue", "show", ISSUE]));
    let line = human
        .lines()
        .find(|l| l.starts_with("Claim: "))
        .unwrap_or_else(|| panic!("{human}"));
    assert!(line.contains("a2"), "{line}");
    assert!(line.contains("submitted"), "{line}");
    assert!(line.contains(PR), "{line}");
    assert!(!line.contains("(you)"), "{line}");
    let human = stdout(&fixture.run(&["--offline", "--agent", "a2", "issue", "show", ISSUE]));
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("Claim: ") && l.contains("(you)")),
        "{human}"
    );
}

#[test]
fn expired_claim_is_the_previous_claim() {
    let fixture = Fixture::new("ctx-expired");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::zero()); // lapses at once

    let envelope = fixture.show(Some("a1"), ISSUE);
    assert!(envelope["data"]["claim"].is_null(), "{envelope}");
    let previous = &envelope["data"]["previous_claim"];
    assert_eq!(previous["agent"], "a2", "{envelope}");
    assert_eq!(previous["status"], "expired", "{envelope}");
    assert!(previous["lease_until"].is_string(), "{envelope}");

    let human = stdout(&fixture.run(&["--offline", "issue", "show", ISSUE]));
    assert!(human.lines().any(|l| l == "Claim: none"), "{human}");
    let line = human
        .lines()
        .find(|l| l.starts_with("Previous claim: "))
        .unwrap_or_else(|| panic!("{human}"));
    assert!(line.contains("a2") && line.contains("expired"), "{line}");
}

#[test]
fn released_claim_is_the_previous_claim() {
    let fixture = Fixture::new("ctx-released");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::hours(1));
    let submit = fixture.run(&[
        "--json", "--agent", "a2", "claim", "submit", ISSUE, "--pr", PR,
    ]);
    assert!(submit.status.success(), "{submit:?}");
    let release = fixture.run(&["--json", "--agent", "a2", "claim", "release", ISSUE]);
    assert_eq!(json_of(&release)["data"]["released"], true);

    let envelope = fixture.show(Some("a1"), ISSUE);
    assert!(envelope["data"]["claim"].is_null(), "{envelope}");
    let previous = &envelope["data"]["previous_claim"];
    assert_eq!(previous["agent"], "a2", "{envelope}");
    assert_eq!(previous["status"], "released", "{envelope}");
    assert_eq!(previous["pr_url"], PR, "{envelope}");

    // A new live claim hides the previous one.
    fixture.claim(ISSUE, "a3", TimeDelta::hours(1));
    let envelope = fixture.show(Some("a1"), ISSUE);
    assert_eq!(envelope["data"]["claim"]["agent"], "a3", "{envelope}");
    assert!(envelope["data"]["previous_claim"].is_null(), "{envelope}");
}

#[test]
fn mark_then_unmark_keeps_the_history_visible() {
    let fixture = Fixture::new("ctx-history");
    fixture.cache_issue(ISSUE);
    let mark = fixture.run(&[
        "--json",
        "--agent",
        "a1",
        "issue",
        "mark",
        ISSUE,
        "--verdict",
        "skip",
        "--reason",
        "too_large",
        "--note",
        "Needs a redesign",
    ]);
    assert!(mark.status.success(), "{mark:?}");
    let unmark = fixture.run(&["--json", "--agent", "a2", "issue", "unmark", ISSUE]);
    assert!(unmark.status.success(), "{unmark:?}");

    let envelope = fixture.show(Some("a3"), ISSUE);
    let data = &envelope["data"];
    assert!(data["issue_mark"].is_null(), "{envelope}");
    let history = data["issue_mark_history"].as_array().unwrap();
    assert_eq!(history.len(), 2, "{envelope}");
    assert_eq!(history[0]["action"], "mark");
    assert_eq!(history[0]["agent"], "a1");
    assert_eq!(history[0]["mark"]["verdict"], "skip");
    assert_eq!(history[1]["action"], "unmark");
    assert_eq!(history[1]["agent"], "a2");
    assert_eq!(history[1]["mark"]["reason"], "too_large");
    assert_eq!(history[1]["mark"]["note"], "Needs a redesign");
    assert!(history[0]["id"].as_i64() < history[1]["id"].as_i64());

    let human = stdout(&fixture.run(&["--offline", "issue", "show", ISSUE]));
    let line = human
        .lines()
        .find(|l| l.starts_with("Mark history: "))
        .unwrap_or_else(|| panic!("{human}"));
    assert!(line.contains("2 event(s)"), "{line}");
    assert!(line.contains("unmark"), "{line}");
    assert!(line.contains("skip"), "{line}");
    assert!(line.contains("Needs a redesign"), "{line}");
}

#[test]
fn history_is_capped_at_the_last_twenty_events_oldest_first() {
    let fixture = Fixture::new("ctx-history-cap");
    fixture.cache_issue(ISSUE);
    {
        let mut store = fixture.store();
        let start = Utc::now() - TimeDelta::days(1);
        for n in 0..25 {
            mark_issue(
                &mut store,
                NewIssueMark {
                    issue: ISSUE.parse().unwrap(),
                    verdict: IssueVerdict::Shortlist,
                    reason: None,
                    note: format!("note {n}"),
                    expires_at: None,
                },
                &"a1".parse().unwrap(),
                start + TimeDelta::minutes(n),
            )
            .unwrap();
        }
    }
    let envelope = fixture.show(None, ISSUE);
    let history = envelope["data"]["issue_mark_history"].as_array().unwrap();
    assert_eq!(history.len(), 20, "{envelope}");
    assert_eq!(history[0]["mark"]["note"], "note 5");
    assert_eq!(history[19]["mark"]["note"], "note 24");
    // The human summary counts every stored event.
    let human = stdout(&fixture.run(&["--offline", "issue", "show", ISSUE]));
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("Mark history: 25 event(s); last: mark by a1")),
        "{human}"
    );
}

#[test]
fn context_adds_no_requests_and_leaves_meta_alone() {
    let fixture = Fixture::new("ctx-meta");
    fixture.cache_issue(ISSUE);
    let before = fixture.show(Some("a1"), ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::hours(1));
    let after = fixture.show(Some("a1"), ISSUE);
    assert_eq!(after["meta"]["requests"], before["meta"]["requests"]);
    assert_eq!(after["meta"]["requests"], 0);
    assert_eq!(after["meta"]["served_304"], before["meta"]["served_304"]);
    assert_eq!(after["meta"]["reminders"], before["meta"]["reminders"]);
    assert_eq!(after["meta"]["warnings"], before["meta"]["warnings"]);
    assert_eq!(after["meta"]["partial"], before["meta"]["partial"]);
}

/// `issue marks` output as sorted `issue verdict` strings.
fn listed(fixture: &Fixture, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["--json", "issue", "marks"];
    args.extend(extra);
    let output = fixture.run(&args);
    assert!(output.status.success(), "{extra:?}: {output:?}");
    let envelope = json_of(&output);
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
    let mut issues: Vec<String> = envelope["data"]
        .as_array()
        .unwrap_or_else(|| panic!("{envelope}"))
        .iter()
        .map(|s| {
            format!(
                "{} {}",
                s["mark"]["issue"].as_str().unwrap(),
                s["mark"]["verdict"].as_str().unwrap()
            )
        })
        .collect();
    issues.sort();
    issues
}

#[test]
fn marks_active_and_changed_filters() {
    let fixture = Fixture::new("ctx-marks-filters");
    let indexed_at = Utc::now() - TimeDelta::days(3);
    for issue in ["o/r#1", "o/r#2", "o/r#3", "x/y#4"] {
        fixture.index(issue, indexed_at, 1);
    }
    let mark = |issue: &str, verdict: &str| {
        let mut args = vec![
            "--json",
            "--agent",
            "a1",
            "issue",
            "mark",
            issue,
            "--verdict",
            verdict,
            "--note",
            "n",
        ];
        if verdict == "skip" {
            args.extend(["--reason", "unclear"]);
        }
        let output = fixture.run(&args);
        assert!(output.status.success(), "{output:?}");
    };
    mark("o/r#1", "skip"); // will change
    mark("o/r#2", "shortlist"); // unchanged
    mark("x/y#4", "skip"); // will change
    {
        // o/r#3: an expired shortlist mark, whose issue changed since.
        let mut store = fixture.store();
        let long_ago = Utc::now() - TimeDelta::days(10);
        mark_issue(
            &mut store,
            NewIssueMark {
                issue: "o/r#3".parse().unwrap(),
                verdict: IssueVerdict::Shortlist,
                reason: None,
                note: "old".into(),
                expires_at: Some(long_ago + TimeDelta::days(1)),
            },
            &"a1".parse().unwrap(),
            long_ago,
        )
        .unwrap();
    }
    // New activity on #1, #3 and #4 after they were marked.
    let later = Utc::now() + TimeDelta::minutes(1);
    fixture.index("o/r#1", later, 2);
    fixture.index("o/r#3", later, 2);
    fixture.index("x/y#4", later, 2);

    // Unchanged default: every mark, expired included.
    assert_eq!(
        listed(&fixture, &[]),
        [
            "o/r#1 skip",
            "o/r#2 shortlist",
            "o/r#3 shortlist",
            "x/y#4 skip"
        ]
    );
    assert_eq!(
        listed(&fixture, &["--active"]),
        ["o/r#1 skip", "o/r#2 shortlist", "x/y#4 skip"]
    );
    assert_eq!(
        listed(&fixture, &["--changed"]),
        ["o/r#1 skip", "o/r#3 shortlist", "x/y#4 skip"]
    );
    assert_eq!(
        listed(&fixture, &["--changed", "--active"]),
        ["o/r#1 skip", "x/y#4 skip"]
    );
    assert_eq!(
        listed(&fixture, &["--changed", "--verdict", "shortlist"]),
        ["o/r#3 shortlist"]
    );
    assert_eq!(
        listed(&fixture, &["--changed", "--repo", "o/r", "--active"]),
        ["o/r#1 skip"]
    );
    assert_eq!(
        listed(&fixture, &["--active", "--verdict", "shortlist"]),
        ["o/r#2 shortlist"]
    );
    assert!(listed(
        &fixture,
        &["--changed", "--repo", "x/y", "--verdict", "shortlist"]
    )
    .is_empty());

    // The new flags are documented in --help.
    let help = stdout(&fixture.run(&["issue", "marks", "--help"]));
    assert!(help.contains("--active"), "{help}");
    assert!(help.contains("--changed"), "{help}");
}

impl Fixture {
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("scout.db")).unwrap()
    }

    /// The status column as stored, before any effective-status mapping.
    fn stored_claim_statuses(&self, issue: &str) -> Vec<(String, String)> {
        let conn = self.sql();
        let mut stmt = conn
            .prepare("SELECT agent_id, status FROM claims WHERE issue_ref = ?1 ORDER BY id")
            .unwrap();
        stmt.query_map([issue], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn mark_cli(&self, agent: &str, verdict: &str, reason: Option<&str>, note: &str) {
        let mut args = vec![
            "--json",
            "--agent",
            agent,
            "issue",
            "mark",
            ISSUE,
            "--verdict",
            verdict,
            "--note",
            note,
        ];
        if let Some(reason) = reason {
            args.extend(["--reason", reason]);
        }
        let output = self.run(&args);
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn unreadable_history_row_degrades_with_a_warning() {
    let fixture = Fixture::new("ctx-unreadable");
    fixture.cache_issue(ISSUE);
    fixture.mark_cli("a1", "skip", Some("unclear"), "first");
    let baseline = fixture.show(Some("a1"), ISSUE);
    assert_eq!(baseline["meta"]["warnings"], json!([]), "{baseline}");

    // A history row written by a newer binary sharing the database: a
    // verdict this version does not know.
    let future = json!({
        "issue": ISSUE,
        "verdict": "defer",
        "note": "revisit next quarter",
        "marked_by": "a9",
        "marked_at": "2026-12-01T00:00:00Z",
        "expires_at": null,
    });
    fixture
        .sql()
        .execute(
            "INSERT INTO issue_mark_history (issue_ref, action, mark_json, agent_id, at)
             VALUES (?1, 'mark', ?2, 'a9', ?3)",
            rusqlite::params![ISSUE, future.to_string(), Utc::now().timestamp()],
        )
        .unwrap();
    fixture.mark_cli("a2", "shortlist", None, "second");

    // The strict reader still refuses; the tolerant one skips the row.
    let issue = ISSUE.parse().unwrap();
    assert!(fixture.store().issue_mark_history(&issue).is_err());
    let (events, skipped) = fixture.store().issue_mark_history_tolerant(&issue).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert!(
        skipped[0].contains("stored issue mark history 2"),
        "{skipped:?}"
    );

    let envelope = fixture.show(Some("a1"), ISSUE);
    let data = &envelope["data"];
    let history = data["issue_mark_history"].as_array().unwrap();
    let ids: Vec<i64> = history.iter().map(|e| e["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [1, 3], "{envelope}");
    assert_eq!(history[1]["mark"]["note"], "second");
    assert_eq!(
        data["issue_mark"]["mark"]["verdict"], "shortlist",
        "{envelope}"
    );
    let warnings = envelope["meta"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{envelope}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains("issue mark history"), "{warning}");
    assert!(warning.contains("stored issue mark history 2"), "{warning}");
    assert_eq!(envelope["meta"]["requests"], 0);
    // Reminders are unaffected: the repository one plus the current mark.
    let kinds: Vec<&str> = envelope["meta"]["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["unmarked", "issue_marked"], "{envelope}");
    assert_eq!(envelope["meta"]["reminders"][1]["note"], "second");
    assert_eq!(envelope["meta"]["partial"], false, "{envelope}");

    let output = fixture.run(&["--offline", "issue", "show", ISSUE]);
    assert!(output.status.success(), "{output:?}");
    let human = stdout(&output);
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("Mark history: 2 event(s); last: mark by a2")),
        "{human}"
    );
}

#[test]
fn submitted_claim_is_live_with_its_pr() {
    let fixture = Fixture::new("ctx-submitted");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::hours(1));
    let submit = fixture.run(&[
        "--json", "--agent", "a2", "claim", "submit", ISSUE, "--pr", PR,
    ]);
    assert!(submit.status.success(), "{submit:?}");

    let envelope = fixture.show(Some("a2"), ISSUE);
    let claim = &envelope["data"]["claim"];
    assert_eq!(claim["agent"], "a2", "{envelope}");
    assert_eq!(claim["status"], "submitted", "{envelope}");
    assert_eq!(claim["pr_url"], PR, "{envelope}");
    assert_eq!(claim["branch"], "fix-branch", "{envelope}");
    assert_eq!(claim["held_by_you"], true, "{envelope}");
    assert!(envelope["data"]["previous_claim"].is_null(), "{envelope}");

    let human = stdout(&fixture.run(&["--offline", "--agent", "a2", "issue", "show", ISSUE]));
    let line = human
        .lines()
        .find(|l| l.starts_with("Claim: "))
        .unwrap_or_else(|| panic!("{human}"));
    assert!(line.starts_with("Claim: a2 (submitted) until "), "{line}");
    assert!(
        line.ends_with(&format!(", branch fix-branch, PR {PR} (you)")),
        "{line}"
    );
}

#[test]
fn lapsed_claim_still_stored_active_is_the_expired_previous_claim() {
    let fixture = Fixture::new("ctx-lapsed");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::zero());
    // No write has expired it yet: the row still says active.
    let stored = vec![("a2".to_owned(), "active".to_owned())];
    assert_eq!(fixture.stored_claim_statuses(ISSUE), stored);

    let envelope = fixture.show(Some("a2"), ISSUE);
    assert!(envelope["data"]["claim"].is_null(), "{envelope}");
    assert_eq!(envelope["data"]["previous_claim"]["agent"], "a2");
    assert_eq!(envelope["data"]["previous_claim"]["status"], "expired");
    // `issue show` only reads: the row is left as it was.
    assert_eq!(fixture.stored_claim_statuses(ISSUE), stored);
}

#[test]
fn an_older_ended_claim_is_hidden_by_a_newer_live_one() {
    let fixture = Fixture::new("ctx-older-ended");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::zero()); // ends at once
    fixture.claim(ISSUE, "a3", TimeDelta::hours(1));

    let envelope = fixture.show(Some("a2"), ISSUE);
    assert_eq!(envelope["data"]["claim"]["agent"], "a3", "{envelope}");
    assert_eq!(envelope["data"]["claim"]["status"], "active", "{envelope}");
    assert_eq!(
        envelope["data"]["claim"]["held_by_you"], false,
        "{envelope}"
    );
    assert!(envelope["data"]["previous_claim"].is_null(), "{envelope}");

    let human = stdout(&fixture.run(&["--offline", "--agent", "a2", "issue", "show", ISSUE]));
    assert!(!human.contains("Previous claim"), "{human}");
}

#[test]
fn human_output_has_the_context_lines_before_the_body() {
    let fixture = Fixture::new("ctx-human");
    fixture.cache_issue(ISSUE);
    fixture.claim(ISSUE, "a2", TimeDelta::hours(1));
    let submit = fixture.run(&[
        "--json", "--agent", "a2", "claim", "submit", ISSUE, "--pr", PR,
    ]);
    assert!(submit.status.success(), "{submit:?}");
    let release = fixture.run(&["--json", "--agent", "a2", "claim", "release", ISSUE]);
    assert!(release.status.success(), "{release:?}");
    fixture.mark_cli("a1", "skip", Some("too_large"), "Needs a redesign");
    let unmark = fixture.run(&["--json", "--agent", "a2", "issue", "unmark", ISSUE]);
    assert!(unmark.status.success(), "{unmark:?}");

    let output = fixture.run(&["--offline", "--agent", "a1", "issue", "show", ISSUE]);
    assert!(output.status.success(), "{output:?}");
    let human = stdout(&output);
    let lines: Vec<&str> = human.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "Claim: none")
        .unwrap_or_else(|| panic!("{human}"));
    assert_eq!(lines[at - 1], "Linked PRs: none", "{human}");
    assert!(
        lines[at + 1].starts_with("Previous claim: a2 (released) until "),
        "{human}"
    );
    assert!(
        lines[at + 1].ends_with(&format!(", branch fix-branch, PR {PR}")),
        "{human}"
    );
    assert!(
        lines[at + 2].starts_with("Mark history: 2 event(s); last: unmark by a2 at "),
        "{human}"
    );
    assert!(
        lines[at + 2].ends_with(" UTC (removed skip, too_large: \"Needs a redesign\")"),
        "{human}"
    );
    assert_eq!(lines[at + 3], "", "{human}");
    assert_eq!(lines[at + 4], "Something is broken.", "{human}");
}

/// A minimal logged gate decision, as `gate start` / `gate pr` store it.
fn log_gate(fixture: &Fixture, kind: &str, agent: &str, verdict: &str, as_of: &str, extra: Value) {
    let mut report = json!({
        "kind": kind,
        "issue": ISSUE,
        "agent": agent,
        "verdict": verdict,
        "raw": {},
        "as_of": as_of,
    });
    report
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let report = serde_json::from_value(report).unwrap();
    fixture.store().log_gate(&report).unwrap();
}

#[test]
fn last_gate_is_the_newest_decision_by_any_agent() {
    let fixture = Fixture::new("ctx-last-gate");
    fixture.cache_issue(ISSUE);
    let envelope = fixture.show(Some("a1"), ISSUE);
    assert!(envelope["data"]["last_gate"].is_null(), "{envelope}");

    log_gate(
        &fixture,
        "start",
        "a1",
        "pass",
        "2026-11-20T12:00:00Z",
        json!({}),
    );
    let finding = json!({
        "reason": "human_required",
        "detail": "the mark on o/r says pr_text: human_written; stop and hand the work to a human",
    });
    log_gate(
        &fixture,
        "pr",
        "a2",
        "blocked",
        "2026-11-20T12:05:00Z",
        json!({ "blocked_by": [finding.clone()] }),
    );

    // a1 sees a2's newer verdict, without a request.
    let envelope = fixture.show(Some("a1"), ISSUE);
    assert_eq!(
        envelope["data"]["last_gate"],
        json!({
            "agent": "a2",
            "kind": "pr",
            "verdict": "blocked",
            "reasons": [finding],
            "as_of": "2026-11-20T12:05:00Z",
        }),
        "{envelope}"
    );
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
    let anonymous = fixture.show(None, ISSUE);
    assert_eq!(anonymous["data"]["last_gate"]["agent"], "a2", "{anonymous}");

    let human = stdout(&fixture.run(&["--offline", "issue", "show", ISSUE]));
    assert!(
        human
            .lines()
            .any(|l| l == "Last gate: pr blocked by a2 at 2026-11-20 12:05 UTC (human_required)"),
        "{human}"
    );
}

#[test]
fn claim_history_keeps_an_earlier_branch_after_a_later_short_claim() {
    let fixture = Fixture::new("ctx-claim-history");
    fixture.cache_issue(ISSUE);
    let envelope = fixture.show(Some("a1"), ISSUE);
    assert_eq!(envelope["data"]["claim_history"], json!([]), "{envelope}");

    // a2 works on a branch, records a PR and releases.
    fixture.claim(ISSUE, "a2", TimeDelta::hours(1));
    let submit = fixture.run(&[
        "--json", "--agent", "a2", "claim", "submit", ISSUE, "--pr", PR,
    ]);
    assert!(submit.status.success(), "{submit:?}");
    let release = fixture.run(&["--json", "--agent", "a2", "claim", "release", ISSUE]);
    assert!(release.status.success(), "{release:?}");
    // a3 takes a throwaway claim (no branch) and releases it.
    let now = Utc::now();
    fixture
        .store()
        .claim_issue(
            &ISSUE.parse().unwrap(),
            &"a3".parse().unwrap(),
            now,
            now + TimeDelta::hours(1),
            None,
        )
        .unwrap();
    let release = fixture.run(&["--json", "--agent", "a3", "claim", "release", ISSUE]);
    assert!(release.status.success(), "{release:?}");

    let envelope = fixture.show(Some("a1"), ISSUE);
    let data = &envelope["data"];
    // `previous_claim` is unchanged: only the latest claim.
    assert_eq!(data["previous_claim"]["agent"], "a3", "{envelope}");
    assert!(data["previous_claim"].get("released_at").is_none());
    let history = data["claim_history"].as_array().unwrap();
    assert_eq!(history.len(), 2, "{envelope}");
    let earlier = &history[0];
    assert_eq!(earlier["agent"], "a2", "{envelope}");
    assert_eq!(earlier["status"], "released", "{envelope}");
    assert_eq!(earlier["branch"], "fix-branch", "{envelope}");
    assert_eq!(earlier["pr_url"], PR, "{envelope}");
    assert!(earlier["claimed_at"].is_string(), "{envelope}");
    assert!(earlier["lease_until"].is_string(), "{envelope}");
    let released: DateTime<Utc> = earlier["released_at"].as_str().unwrap().parse().unwrap();
    assert!(released <= Utc::now(), "{released}");
    let later = &history[1];
    assert_eq!(later["agent"], "a3", "{envelope}");
    assert_eq!(later["status"], "released", "{envelope}");
    assert!(later.get("branch").is_none(), "{envelope}");
    assert!(later["released_at"].is_string(), "{envelope}");
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");

    // Human output lists the earlier claim the previous-claim line hides.
    let human = stdout(&fixture.run(&["--offline", "issue", "show", ISSUE]));
    let lines: Vec<&str> = human.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "Earlier claims (oldest first):")
        .unwrap_or_else(|| panic!("{human}"));
    assert!(
        lines[at + 1].starts_with("  a2 (released) until "),
        "{human}"
    );
    assert!(
        lines[at + 1].contains(&format!(", branch fix-branch, PR {PR}, released ")),
        "{human}"
    );
    assert!(!lines[at + 2].starts_with("  a3"), "{human}");
}

#[test]
fn claim_history_keeps_the_last_ten_claims() {
    let fixture = Fixture::new("ctx-claim-history-cap");
    fixture.cache_issue(ISSUE);
    let start = Utc::now() - TimeDelta::hours(1);
    {
        let mut store = fixture.store();
        for i in 0..12 {
            let at = start + TimeDelta::minutes(i);
            let agent = format!("a{i}");
            store
                .claim_issue(
                    &ISSUE.parse().unwrap(),
                    &agent.parse().unwrap(),
                    at,
                    at + TimeDelta::seconds(30),
                    None,
                )
                .unwrap();
        }
    }
    let envelope = fixture.show(None, ISSUE);
    let agents: Vec<_> = envelope["data"]["claim_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["agent"].as_str().unwrap().to_owned())
        .collect();
    let expected: Vec<_> = (2..12).map(|i| format!("a{i}")).collect();
    assert_eq!(agents, expected, "{envelope}");
}
