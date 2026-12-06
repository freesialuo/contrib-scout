//! Discovery pipeline and local candidates, FixtureTransport only (§5, §5b, §7, §13).

use anyhow::anyhow;
use chrono::{SecondsFormat, TimeDelta, Utc};
use contrib_scout_core::config::Config;
use contrib_scout_core::discover::DiscoverReport;
use contrib_scout_core::discover::{
    search_path, search_query, CandidateQuery, DiscoverQuery, Discovery, Pipeline, Stage,
};
use contrib_scout_core::gateway::{Budget, Gateway, HostPolicy};
use contrib_scout_core::index::{IssueIndexer, SyncReport, SyncSkip};
use contrib_scout_core::models::{
    ClaimStatus, Evidence, IssueDetail, IssueRef, PolicyMark, PolicyScope, ReminderKind, Stance,
};
use contrib_scout_core::repo_marks::{RepoMark, RepoVerdict};
use contrib_scout_core::store::{SharedStore, Store, SyncState};
use contrib_scout_core::transport::fixture::Recorded;
use contrib_scout_core::transport::{ApiResponse, FixtureTransport};
use contrib_scout_core::{Freshness, Live, LiveRead, RepoName};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Records sync calls; the issue rows are inserted by the test.
#[derive(Default)]
struct FakeIndexer {
    synced: Mutex<Vec<String>>,
}

impl IssueIndexer for FakeIndexer {
    fn sync(&self, repo: &RepoName, _mode: Freshness) -> anyhow::Result<SyncReport> {
        self.synced.lock().unwrap().push(repo.to_string());
        Ok(SyncReport::new(repo))
    }

    fn issue(&self, _issue: &IssueRef, _mode: Freshness) -> anyhow::Result<IssueDetail> {
        Err(anyhow!("not used"))
    }

    fn issue_live(&self, _issue: &IssueRef, _live: LiveRead) -> anyhow::Result<Live<IssueDetail>> {
        Err(anyhow!("not used"))
    }
}

struct Harness {
    fixture: Arc<FixtureTransport>,
    store: SharedStore,
    indexer: Arc<FakeIndexer>,
    pipeline: Pipeline,
    db: PathBuf,
}

fn harness(name: &str, budget: u32) -> Harness {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("discover-{name}-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("scout.db");
    let store = Store::open(&db).unwrap().shared();
    let fixture = Arc::new(FixtureTransport::new());
    let gateway = Gateway::new(fixture.clone(), HostPolicy::default(), Budget::new(budget))
        .with_cache(store.clone())
        .with_sleep(Arc::new(|_| {}));
    let indexer = Arc::new(FakeIndexer::default());
    let pipeline = Pipeline::new(Arc::new(gateway), store.clone(), Config::default())
        .with_indexer(indexer.clone());
    Harness {
        fixture,
        store,
        indexer,
        pipeline,
        db,
    }
}

fn ago(days: i64) -> String {
    (Utc::now() - TimeDelta::days(days)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn ts(days: i64) -> i64 {
    (Utc::now() - TimeDelta::days(days)).timestamp()
}

fn mark(target: &str, stance: Stance) -> PolicyMark {
    let now = Utc::now();
    PolicyMark {
        target: target.parse().unwrap(),
        stance,
        scope: PolicyScope::default(),
        requirements: Vec::new(),
        evidence: vec![Evidence {
            path: "CONTRIBUTING.md".into(),
            lines: None,
            url: format!("https://github.com/{target}/blob/abc/CONTRIBUTING.md"),
            excerpt: "No AI-generated pull requests.".into(),
        }],
        note: "no AI PRs".into(),
        marked_by: "agent-a".parse().unwrap(),
        marked_at: now,
        expires_at: now + TimeDelta::days(90),
    }
}

fn repo_json(name: &str, archived: bool) -> Value {
    json!({
        "full_name": name, "archived": archived, "fork": false,
        "license": {"spdx_id": "Apache-2.0"}, "default_branch": "main",
        "language": "Rust", "topics": ["cli"], "stargazers_count": 10,
        "pushed_at": ago(2),
    })
}

fn activity_json() -> Value {
    json!({"data": {"repository": {
        "pullRequests": {"nodes": [
            {"authorAssociation": "CONTRIBUTOR", "merged": true, "createdAt": ago(10),
             "mergedAt": ago(9), "author": {"login": "outsider"},
             "comments": {"nodes": []}, "reviews": {"nodes": []}}
        ]},
        "issues": {"nodes": []}
    }}})
}

fn search_json(repos: &[&str]) -> Value {
    let items: Vec<Value> = repos
        .iter()
        .enumerate()
        .map(|(i, repo)| {
            json!({"number": i + 1, "repository_url": format!("https://api.github.com/repos/{repo}")})
        })
        .collect();
    json!({"total_count": items.len(), "incomplete_results": false, "items": items})
}

#[allow(clippy::too_many_arguments)]
fn insert_issue(
    db: &PathBuf,
    repo: &str,
    number: i64,
    state: &str,
    labels: &[&str],
    assignees: &[&str],
    comments: i64,
    raw: Value,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO issues (repo, number, title, state, labels_json, assignees_json, comments,
             created_at, updated_at, raw_json, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            repo,
            number,
            format!("issue {number}"),
            state,
            serde_json::to_string(labels).unwrap(),
            serde_json::to_string(assignees).unwrap(),
            comments,
            ts(20),
            ts(3),
            raw.to_string(),
            ts(0),
        ],
    )
    .unwrap();
}

fn insert_issue_mark(
    db: &PathBuf,
    repo: &str,
    number: i64,
    verdict: &str,
    seen_comments: i64,
    expires_at: Option<i64>,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO issue_marks (issue_ref, repo, number, verdict, reason, note, seen_updated_at,
             seen_comments, marked_by, marked_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, 'agent-a', ?8, ?9)",
        params![
            format!("{repo}#{number}"),
            repo,
            number,
            verdict,
            format!("{verdict} note"),
            ts(3),
            seen_comments,
            ts(1),
            expires_at,
        ],
    )
    .unwrap();
}

fn query() -> DiscoverQuery {
    DiscoverQuery {
        language: Some("rust".into()),
        limit: 10,
        ..DiscoverQuery::default()
    }
}

fn paths(fixture: &FixtureTransport) -> Vec<String> {
    fixture
        .requests()
        .iter()
        .map(|r| match r {
            Recorded::Get(request) => request.path.clone(),
            Recorded::Graphql { variables, .. } => format!("graphql {}", variables["name"]),
        })
        .collect()
}

#[test]
fn search_query_has_default_label_and_language() {
    let q = search_query(&query());
    assert_eq!(
        q,
        "is:issue is:open no:assignee archived:false label:\"good first issue\" language:rust"
    );
    let path = search_path(&q);
    assert!(
        path.starts_with("/search/issues?q=is%3Aissue%20is%3Aopen"),
        "{path}"
    );
    assert!(
        path.ends_with("&sort=updated&order=desc&per_page=100"),
        "{path}"
    );
}

/// Cold run: search, then per repo in search order. `b/banned` costs zero
/// requests; `c/archived` is dropped at metadata before any activity query.
fn script_cold_run(h: &Harness) {
    let q = query();
    h.fixture.expect_get(
        search_path(&search_query(&q)),
        ApiResponse::json(
            200,
            &search_json(&["a/one", "b/banned", "c/archived", "a/one"]),
        ),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)).with_etag("\"e1\""),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));
    h.fixture.expect_get(
        "/repos/c/archived",
        ApiResponse::json(200, &repo_json("c/archived", true)),
    );
}

#[test]
fn discover_cold_then_warm_within_ttl_makes_zero_requests() {
    let h = harness("warm", 50);
    h.store
        .lock()
        .unwrap()
        .put_mark(&mark("b/banned", Stance::Bans))
        .unwrap();
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    insert_issue(&h.db, "a/one", 2, "open", &["bug"], &[], 0, json!({}));
    script_cold_run(&h);

    let report = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert_eq!(h.fixture.request_count(), 4);
    let cold = paths(&h.fixture);
    assert!(cold.iter().all(|p| !p.contains("banned")), "{cold:?}");
    assert_eq!(
        cold.iter().filter(|p| p.starts_with("graphql")).count(),
        1,
        "activity only for a/one: {cold:?}"
    );

    assert_eq!(report.repos.len(), 1);
    let kept = &report.repos[0];
    assert_eq!(kept.profile.repo.to_string(), "a/one");
    assert!(kept.profile.activity.is_some());
    assert_eq!(kept.candidates.len(), 1, "only the labelled issue");
    assert_eq!(kept.candidates[0].issue.issue.number, 1);
    assert_eq!(report.excluded_marked, 1);
    assert!(report.unchecked.is_empty(), "{:?}", report.unchecked);
    let stages: Vec<(String, Stage)> = report
        .excluded
        .iter()
        .map(|e| (e.repo.to_string(), e.stage))
        .collect();
    assert_eq!(
        stages,
        [
            ("b/banned".to_owned(), Stage::PolicyMark),
            ("c/archived".to_owned(), Stage::Metadata)
        ]
    );
    // Every touched repo gets a reminder; marked and unmarked.
    let kinds: Vec<(String, ReminderKind)> = report
        .reminders
        .iter()
        .map(|r| (r.repo.to_string(), r.kind.clone()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("a/one".to_owned(), ReminderKind::Unmarked),
            ("b/banned".to_owned(), ReminderKind::Marked),
            ("c/archived".to_owned(), ReminderKind::Unmarked)
        ]
    );
    assert_eq!(*h.indexer.synced.lock().unwrap(), ["a/one"]);

    // Warm: everything within its TTL.
    let warm = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    assert_eq!(
        h.fixture.request_count(),
        4,
        "warm run must not send requests"
    );
    assert_eq!(warm.repos.len(), 1);
    assert_eq!(warm.excluded_marked, 1);
    assert_eq!(warm.new_repos, 0);
    assert_eq!(h.pipeline.gateway.metrics().requests, 4);
}

#[test]
fn a_search_run_saved_in_the_future_counts_as_expired() {
    let h = harness("future-run", 50);
    h.store
        .lock()
        .unwrap()
        .put_mark(&mark("b/banned", Stance::Bans))
        .unwrap();
    script_cold_run(&h);
    h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();

    // The clock was a day ahead when the run was saved, then corrected.
    let future = (Utc::now() + TimeDelta::days(1)).timestamp();
    let conn = Connection::open(&h.db).unwrap();
    conn.execute("UPDATE discover_runs SET fetched_at = ?1", params![future])
        .unwrap();
    h.pipeline.discover(&query(), Freshness::Default).unwrap();
    // Not reused as fresh: the search was read again (here from the HTTP
    // cache, whose own clock check passed) and the run re-saved.
    let saved: i64 = conn
        .query_row("SELECT MAX(fetched_at) FROM discover_runs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(saved <= Utc::now().timestamp(), "run kept its future time");
    assert_eq!(h.fixture.request_count(), 4);
}

#[test]
fn include_marked_keeps_bans_repo_without_activity() {
    let h = harness("include", 50);
    h.store
        .lock()
        .unwrap()
        .put_mark(&mark("b", Stance::Bans))
        .unwrap();
    insert_issue(
        &h.db,
        "b/banned",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    let q = DiscoverQuery {
        include_marked: true,
        ..query()
    };
    h.fixture.expect_get(
        search_path(&search_query(&q)),
        ApiResponse::json(200, &search_json(&["b/banned"])),
    );
    h.fixture.expect_get(
        "/repos/b/banned",
        ApiResponse::json(200, &repo_json("b/banned", false)),
    );
    let report = h.pipeline.discover(&q, Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert_eq!(report.excluded_marked, 0);
    assert_eq!(report.repos.len(), 1);
    assert!(
        report.repos[0].profile.activity.is_none(),
        "no activity for Bans"
    );
    assert_eq!(report.reminders[0].kind, ReminderKind::Marked);
    assert_eq!(
        report.reminders[0].target.as_ref().unwrap().to_string(),
        "b"
    );
}

#[test]
fn graphql_errors_surface_as_warnings_in_discover() {
    let h = harness("gqlerr", 50);
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture.expect_graphql(ApiResponse::json(
        200,
        &json!({"data": null, "errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]}),
    ));
    let report = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.partial);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("API rate limit exceeded")),
        "{:?}",
        report.warnings
    );
    // The repo stays, scored without activity.
    assert_eq!(report.repos.len(), 1);
    assert!(report.repos[0].profile.activity.is_none());
}

#[test]
fn budget_exhaustion_stops_the_run_with_partial_results() {
    let h = harness("budget", 2);
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one", "c/two"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    let report = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.partial);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("stopped at a/one")));
    assert_eq!(report.reminders.len(), 1, "c/two was never touched");
    // Stopped at a/one's activity stage: neither repository was evaluated.
    let unchecked: Vec<String> = report.unchecked.iter().map(ToString::to_string).collect();
    assert_eq!(unchecked, ["a/one", "c/two"]);
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
}

#[test]
fn a_run_stopped_at_metadata_lists_every_repository_it_did_not_evaluate() {
    let h = harness("unchecked", 1);
    h.store
        .lock()
        .unwrap()
        .put_mark(&mark("x/banned", Stance::Bans))
        .unwrap();
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["x/banned", "a/one", "c/two"])),
    );
    let report = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.partial);
    // The Bans repository was evaluated (zero requests) and excluded; the
    // budget ran out on a/one's metadata, so a/one and c/two went unchecked.
    let excluded: Vec<String> = report.excluded.iter().map(|e| e.repo.to_string()).collect();
    assert_eq!(excluded, ["x/banned"]);
    let unchecked: Vec<String> = report.unchecked.iter().map(ToString::to_string).collect();
    assert_eq!(unchecked, ["a/one", "c/two"]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["unchecked"], json!(["a/one", "c/two"]));
}

#[test]
fn explain_makes_no_requests() {
    let h = harness("explain", 50);
    let cold = h.pipeline.plan(&query(), Freshness::Default).unwrap();
    assert_eq!(h.fixture.request_count(), 0);
    assert!(!cold.search_cached);
    assert_eq!(cold.estimated_requests, 1 + 3 * 10);
    h.store
        .lock()
        .unwrap()
        .put_mark(&mark("b/banned", Stance::Bans))
        .unwrap();

    script_cold_run(&h);
    h.pipeline.discover(&query(), Freshness::Default).unwrap();
    let before = h.fixture.request_count();
    let warm = h.pipeline.plan(&query(), Freshness::Default).unwrap();
    assert_eq!(h.fixture.request_count(), before);
    assert!(warm.search_cached);
    assert_eq!(warm.known_repos.len(), 3);
    // b/banned is excluded, c/archived fails metadata from cache; only a/one's index sync remains.
    assert_eq!(warm.estimated_requests, 1);
    assert_eq!(warm.reminders.len(), 3);

    let offline = h.pipeline.plan(&query(), Freshness::Offline).unwrap();
    assert_eq!(offline.estimated_requests, 0);
}

#[test]
fn candidates_are_local_and_honor_issue_and_policy_marks() {
    let h = harness("candidates", 50);
    {
        let mut store = h.store.lock().unwrap();
        store.put_mark(&mark("b/banned", Stance::Bans)).unwrap();
    }
    let gfi = &["good first issue"][..];
    insert_issue(&h.db, "a/one", 1, "open", gfi, &[], 0, json!({}));
    insert_issue(&h.db, "a/one", 2, "open", gfi, &[], 0, json!({}));
    insert_issue(&h.db, "a/one", 3, "open", &["bug"], &[], 5, json!({}));
    insert_issue(&h.db, "b/banned", 4, "open", gfi, &[], 0, json!({}));
    insert_issue(&h.db, "a/one", 5, "open", gfi, &["someone"], 0, json!({}));
    insert_issue(&h.db, "a/one", 6, "closed", gfi, &[], 0, json!({}));
    insert_issue(
        &h.db,
        "a/one",
        7,
        "open",
        gfi,
        &[],
        0,
        json!({"pull_request": {"url": "x"}}),
    );
    insert_issue(&h.db, "a/one", 8, "open", gfi, &[], 0, json!({}));
    insert_issue_mark(&h.db, "a/one", 2, "skip", 0, None);
    // Shortlisted with a stale snapshot (5 comments now, 2 when marked).
    insert_issue_mark(&h.db, "a/one", 3, "shortlist", 2, None);
    // An expired skip mark no longer applies.
    insert_issue_mark(&h.db, "a/one", 8, "skip", 0, Some(ts(1)));

    let report = h
        .pipeline
        .candidates(&CandidateQuery {
            limit: 20,
            ..CandidateQuery::default()
        })
        .unwrap();
    assert_eq!(
        h.fixture.request_count(),
        0,
        "candidates makes zero requests"
    );
    let numbers: Vec<u64> = report
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    assert_eq!(numbers[0], 3, "shortlist ranks first: {numbers:?}");
    let mut rest = numbers[1..].to_vec();
    rest.sort_unstable();
    assert_eq!(rest, [1, 8]);
    let shortlisted = report.candidates[0].mark.as_ref().unwrap();
    assert!(shortlisted.changed_since_mark);
    assert_eq!(shortlisted.note, "shortlist note");
    assert_eq!(report.excluded_skipped, 1);
    assert_eq!(report.excluded_marked, 1);
    let reminded: Vec<String> = report
        .reminders
        .iter()
        .map(|r| r.repo.to_string())
        .collect();
    assert_eq!(reminded, ["a/one", "b/banned"]);

    // min_score drops low scores but never the shortlist.
    let strict = h
        .pipeline
        .candidates(&CandidateQuery {
            min_score: Some(99.0),
            limit: 20,
            ..CandidateQuery::default()
        })
        .unwrap();
    let numbers: Vec<u64> = strict
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    assert_eq!(numbers, [3]);

    let all = h
        .pipeline
        .candidates(&CandidateQuery {
            limit: 20,
            include_marked: true,
            ..CandidateQuery::default()
        })
        .unwrap();
    let mut numbers: Vec<u64> = all
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, [1, 2, 3, 4, 8]);
    assert_eq!(all.excluded_marked, 0);
    assert_eq!(all.excluded_skipped, 0);
    assert_eq!(h.fixture.request_count(), 0);
}

#[test]
fn candidates_language_filter_uses_cached_profiles() {
    let h = harness("lang", 50);
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    insert_issue(
        &h.db,
        "z/other",
        2,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    use contrib_scout_core::profile::RepoProfiler;
    h.pipeline
        .profiler
        .profile(&"a/one".parse().unwrap(), Freshness::Default)
        .unwrap();
    let report = h
        .pipeline
        .candidates(&CandidateQuery {
            language: Some("rust".into()),
            limit: 5,
            ..CandidateQuery::default()
        })
        .unwrap();
    let numbers: Vec<u64> = report
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    assert_eq!(numbers, [1]);
}

// --- claim-aware, filterable candidates ---

fn numbers_of(report: &contrib_scout_core::discover::CandidatesReport) -> Vec<u64> {
    let mut numbers: Vec<u64> = report
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    numbers.sort_unstable();
    numbers
}

fn claim(h: &Harness, issue: &str, agent: &str, started_hours_ago: i64, lease_hours: i64) {
    let start = Utc::now() - TimeDelta::hours(started_hours_ago);
    h.store
        .lock()
        .unwrap()
        .claim_issue(
            &issue.parse().unwrap(),
            &agent.parse().unwrap(),
            start,
            start + TimeDelta::hours(lease_hours),
            None,
        )
        .unwrap();
}

fn submit(h: &Harness, issue: &str, agent: &str, lease_hours: i64) {
    let now = Utc::now();
    let submitted = h
        .store
        .lock()
        .unwrap()
        .submit_claim(
            &issue.parse().unwrap(),
            &agent.parse().unwrap(),
            now,
            now + TimeDelta::hours(lease_hours),
            "https://github.com/a/one/pull/99",
        )
        .unwrap();
    assert!(submitted.is_some(), "{agent} holds {issue}");
}

#[test]
fn candidates_treat_submitted_claims_as_claimed() {
    let h = harness("submitted-claims", 50);
    let gfi = &["good first issue"][..];
    for number in 1..=3 {
        insert_issue(&h.db, "a/one", number, "open", gfi, &[], 0, json!({}));
    }
    claim(&h, "a/one#1", "agent-b", 0, 48);
    submit(&h, "a/one#1", "agent-b", 48);
    claim(&h, "a/one#2", "agent-a", 0, 48);
    submit(&h, "a/one#2", "agent-a", 48);
    // Submitted, then the lease lapsed: it no longer hides anything.
    claim(&h, "a/one#3", "agent-b", 0, 48);
    submit(&h, "a/one#3", "agent-b", 0);

    let as_agent = |agent: Option<&str>, include_claimed: bool| {
        h.pipeline
            .candidates(&CandidateQuery {
                limit: 20,
                agent: agent.map(|a| a.parse().unwrap()),
                include_claimed,
                ..CandidateQuery::default()
            })
            .unwrap()
    };
    let claim_of = |report: &contrib_scout_core::discover::CandidatesReport, number: u64| {
        report
            .candidates
            .iter()
            .find(|c| c.issue.issue.number == number)
            .unwrap()
            .claim
            .clone()
    };

    // Another agent's submitted claim hides the issue; the holder sees its own.
    let mine = as_agent(Some("agent-a"), false);
    assert_eq!(numbers_of(&mine), [2, 3]);
    assert_eq!(mine.excluded_claimed, 1);
    let own = claim_of(&mine, 2).expect("own submitted claim is reported");
    assert_eq!(own.agent.as_str(), "agent-a");
    assert_eq!(own.status, ClaimStatus::Submitted);
    assert_eq!(
        own.pr_url.as_deref(),
        Some("https://github.com/a/one/pull/99")
    );
    assert_eq!(
        claim_of(&mine, 3),
        None,
        "a lapsed submitted claim hides nothing"
    );

    let all = as_agent(Some("agent-a"), true);
    assert_eq!(numbers_of(&all), [1, 2, 3]);
    let other = claim_of(&all, 1).expect("shown with --include-claimed");
    assert_eq!(other.agent.as_str(), "agent-b");
    assert_eq!(other.status, ClaimStatus::Submitted);
    let value = serde_json::to_value(&all).unwrap();
    let listed = value["candidates"].as_array().unwrap();
    let one = listed
        .iter()
        .find(|c| c["issue"]["issue"] == "a/one#1")
        .unwrap();
    assert_eq!(one["claim"]["status"], "submitted", "{one}");
    assert_eq!(one["claim"]["pr_url"], "https://github.com/a/one/pull/99");

    assert_eq!(numbers_of(&as_agent(None, false)), [3]);
}

#[test]
fn candidates_hide_issues_actively_claimed_by_other_agents() {
    let h = harness("claims", 50);
    let gfi = &["good first issue"][..];
    for number in 1..=3 {
        insert_issue(&h.db, "a/one", number, "open", gfi, &[], 0, json!({}));
    }
    claim(&h, "a/one#1", "agent-b", 0, 48);
    claim(&h, "a/one#2", "agent-a", 0, 48);
    // Started 3h ago with a 1h lease: expired, hides nothing.
    claim(&h, "a/one#3", "agent-b", 3, 1);

    let as_agent = |agent: Option<&str>, include_claimed: bool| {
        h.pipeline
            .candidates(&CandidateQuery {
                limit: 20,
                agent: agent.map(|a| a.parse().unwrap()),
                include_claimed,
                ..CandidateQuery::default()
            })
            .unwrap()
    };

    let mine = as_agent(Some("agent-a"), false);
    assert_eq!(numbers_of(&mine), [2, 3], "other agent's claim hidden");
    assert_eq!(mine.excluded_claimed, 1);
    let own = mine
        .candidates
        .iter()
        .find(|c| c.issue.issue.number == 2)
        .unwrap();
    let own_claim = own.claim.as_ref().expect("own claim is reported");
    assert_eq!(own_claim.agent.as_str(), "agent-a");
    assert!(own_claim.lease_until > Utc::now());
    let expired = mine
        .candidates
        .iter()
        .find(|c| c.issue.issue.number == 3)
        .unwrap();
    assert_eq!(expired.claim, None, "an expired lease is not a claim");

    let anonymous = as_agent(None, false);
    assert_eq!(numbers_of(&anonymous), [3], "no agent id hides every claim");
    assert_eq!(anonymous.excluded_claimed, 2);

    let all = as_agent(None, true);
    assert_eq!(numbers_of(&all), [1, 2, 3]);
    assert_eq!(all.excluded_claimed, 0);
    let other = all
        .candidates
        .iter()
        .find(|c| c.issue.issue.number == 1)
        .unwrap();
    assert_eq!(other.claim.as_ref().unwrap().agent.as_str(), "agent-b");
    let value = serde_json::to_value(&all).unwrap();
    assert_eq!(value["excluded_claimed"], 0);
    let listed = value["candidates"].as_array().unwrap();
    let with_claim = listed
        .iter()
        .find(|c| c["issue"]["issue"] == "a/one#1")
        .unwrap_or_else(|| panic!("{value}"));
    assert_eq!(with_claim["claim"]["agent"], "agent-b");
    assert!(
        with_claim["claim"]["lease_until"].is_string(),
        "{with_claim}"
    );
    let without = listed
        .iter()
        .find(|c| c["issue"]["issue"] == "a/one#3")
        .unwrap();
    assert!(without.get("claim").is_none(), "{without}");

    // Released claims stop hiding the issue.
    let released = h
        .store
        .lock()
        .unwrap()
        .release_claim(
            &"a/one#1".parse().unwrap(),
            &"agent-b".parse().unwrap(),
            Utc::now(),
        )
        .unwrap();
    assert!(released);
    let after = as_agent(Some("agent-a"), false);
    assert_eq!(numbers_of(&after), [1, 2, 3]);
    assert_eq!(after.excluded_claimed, 0);
    assert_eq!(
        h.fixture.request_count(),
        0,
        "candidates makes zero requests"
    );
}

#[test]
fn candidates_lease_expiry_makes_the_issue_visible_again() {
    let h = harness("claims-expiry", 50);
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    // A lease that ends in the past is expired, even before any write marks it so.
    claim(&h, "a/one#1", "agent-b", 2, 1);
    let report = h
        .pipeline
        .candidates(&CandidateQuery {
            limit: 20,
            ..CandidateQuery::default()
        })
        .unwrap();
    assert_eq!(numbers_of(&report), [1]);
    assert_eq!(report.excluded_claimed, 0);
    assert_eq!(report.candidates[0].claim, None);
}

#[test]
fn candidates_filter_by_repo_and_labels() {
    let h = harness("filters", 50);
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["Good First Issue", "help wanted"],
        &[],
        0,
        json!({}),
    );
    insert_issue(
        &h.db,
        "a/one",
        2,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    insert_issue(
        &h.db,
        "B/Two",
        3,
        "open",
        &["good first issue", "Help Wanted"],
        &[],
        0,
        json!({}),
    );
    insert_issue(&h.db, "c/three", 4, "open", &["bug"], &[], 0, json!({}));
    claim(&h, "c/three#4", "agent-b", 0, 48);

    let run = |repos: &[&str], labels: &[&str]| {
        h.pipeline
            .candidates(&CandidateQuery {
                limit: 20,
                repos: repos.iter().map(|r| r.parse().unwrap()).collect(),
                labels: labels.iter().map(|l| (*l).to_owned()).collect(),
                ..CandidateQuery::default()
            })
            .unwrap()
    };

    // Repository match is case-insensitive, for one repo and for several.
    assert_eq!(numbers_of(&run(&["b/two"], &[])), [3]);
    assert_eq!(numbers_of(&run(&["a/one", "B/TWO"], &[])), [1, 2, 3]);
    // A claimed issue outside the filter is not counted.
    assert_eq!(run(&["a/one"], &[]).excluded_claimed, 0);
    assert_eq!(run(&[], &[]).excluded_claimed, 1);

    // Labels: case-insensitive, and several labels must all be present.
    assert_eq!(numbers_of(&run(&[], &["GOOD FIRST ISSUE"])), [1, 2, 3]);
    assert_eq!(
        numbers_of(&run(&[], &["good first issue", "HELP WANTED"])),
        [1, 3]
    );
    assert_eq!(numbers_of(&run(&["a/one"], &["help wanted"])), [1]);
    assert_eq!(numbers_of(&run(&[], &["nope"])), Vec::<u64>::new());
    assert_eq!(h.fixture.request_count(), 0);
}

// --- labels the policy mark forbids for AI work (scope.forbidden_labels) ---

fn restricts(target: &str, forbidden: &[&str]) -> PolicyMark {
    let mut mark = mark(target, Stance::Restricts);
    mark.scope.forbidden_labels = forbidden.iter().map(|l| (*l).to_owned()).collect();
    mark
}

#[test]
fn candidates_exclude_issues_with_labels_the_policy_mark_forbids() {
    let h = harness("forbidden", 50);
    {
        let mut store = h.store.lock().unwrap();
        // Repo mark, spelled differently from the issue's label.
        store
            .put_mark(&restricts("a/one", &["good-first-issue"]))
            .unwrap();
        // Org mark applies to every repository of the org.
        store.put_mark(&restricts("o", &["help wanted"])).unwrap();
        // A repo mark overrides its org's mark.
        store
            .put_mark(&restricts("p", &["good first issue"]))
            .unwrap();
        store.put_mark(&restricts("p/kept", &[])).unwrap();
    }
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["bug", "Good First Issue"],
        &[],
        0,
        json!({}),
    );
    insert_issue(&h.db, "a/one", 2, "open", &["bug"], &[], 0, json!({}));
    insert_issue(&h.db, "o/x", 3, "open", &["Help_Wanted"], &[], 0, json!({}));
    insert_issue(
        &h.db,
        "p/kept",
        4,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    insert_issue(
        &h.db,
        "p/other",
        5,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );

    let report = h
        .pipeline
        .candidates(&CandidateQuery {
            limit: 20,
            ..CandidateQuery::default()
        })
        .unwrap();
    assert_eq!(numbers_of(&report), [2, 4]);
    assert_eq!(report.excluded_forbidden_label, 3);
    assert_eq!(report.excluded_marked, 0);
    assert!(report
        .candidates
        .iter()
        .all(|c| c.forbidden_label.is_none()));
    let data = serde_json::to_value(&report).unwrap();
    assert_eq!(data["excluded_forbidden_label"], 3);
    assert!(
        data["candidates"][0].get("forbidden_label").is_none(),
        "absent unless set: {data}"
    );

    // --include-marked shows them, annotated with the label as on the issue.
    let all = h
        .pipeline
        .candidates(&CandidateQuery {
            limit: 20,
            include_marked: true,
            ..CandidateQuery::default()
        })
        .unwrap();
    assert_eq!(numbers_of(&all), [1, 2, 3, 4, 5]);
    assert_eq!(all.excluded_forbidden_label, 0);
    let mut annotated: Vec<(u64, Option<&str>)> = all
        .candidates
        .iter()
        .map(|c| (c.issue.issue.number, c.forbidden_label.as_deref()))
        .collect();
    annotated.sort_unstable();
    assert_eq!(
        annotated,
        [
            (1, Some("Good First Issue")),
            (2, None),
            (3, Some("Help_Wanted")),
            (4, None),
            (5, Some("good first issue")),
        ]
    );
    assert_eq!(
        h.fixture.request_count(),
        0,
        "candidates makes zero requests"
    );
}

/// `candidates` uses the gate's own comparison ([`PolicyScope::forbids_label`]),
/// so every spelling `gate start` blocks (see `tests/gate.rs`) is hidden here too.
#[test]
fn candidates_and_gate_share_the_forbidden_label_comparison() {
    for (n, (label, forbidden)) in [
        ("good-first-issue", "Good First Issue"),
        ("Good_First  Issue ", "good first issue"),
        ("ÄRGER-Label", "ärger label"),
    ]
    .into_iter()
    .enumerate()
    {
        let h = harness(&format!("forbidden-agree-{n}"), 50);
        let scope = PolicyScope {
            forbidden_labels: vec![forbidden.into()],
            ..PolicyScope::default()
        };
        assert!(scope.forbids_label(label), "{label:?} vs {forbidden:?}");
        assert!(!scope.forbids_label("good first"), "no prefix match");
        h.store
            .lock()
            .unwrap()
            .put_mark(&restricts("a/one", &[forbidden]))
            .unwrap();
        insert_issue(&h.db, "a/one", 1, "open", &[label], &[], 0, json!({}));
        let report = h
            .pipeline
            .candidates(&CandidateQuery {
                limit: 20,
                ..CandidateQuery::default()
            })
            .unwrap();
        assert_eq!(numbers_of(&report), Vec::<u64>::new(), "{label:?}");
        assert_eq!(report.excluded_forbidden_label, 1, "{label:?}");
    }
}

#[test]
fn discover_excludes_issues_with_labels_the_policy_mark_forbids() {
    let h = harness("discover-forbidden", 50);
    h.store
        .lock()
        .unwrap()
        .put_mark(&restricts("a", &["Good-First-Issue"]))
        .unwrap();
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    insert_issue(
        &h.db,
        "a/one",
        2,
        "open",
        &["help wanted"],
        &[],
        0,
        json!({}),
    );
    let q = DiscoverQuery {
        labels: vec!["good first issue".into(), "help wanted".into()],
        ..query()
    };
    h.fixture.expect_get(
        search_path(&search_query(&q)),
        ApiResponse::json(200, &search_json(&["a/one"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));

    let report = h.pipeline.discover(&q, Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert_eq!(report.repos.len(), 1);
    let numbers: Vec<u64> = report.repos[0]
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    assert_eq!(numbers, [2]);
    assert_eq!(report.excluded_forbidden_label, 1);
    assert_eq!(report.excluded_marked, 0);

    // Warm run with include_marked: shown and annotated, no new requests.
    let all = h
        .pipeline
        .discover(
            &DiscoverQuery {
                include_marked: true,
                ..q
            },
            Freshness::Default,
        )
        .unwrap();
    assert_eq!(h.fixture.request_count(), 3);
    assert_eq!(all.excluded_forbidden_label, 0);
    let mut annotated: Vec<(u64, Option<String>)> = all.repos[0]
        .candidates
        .iter()
        .map(|c| (c.issue.issue.number, c.forbidden_label.clone()))
        .collect();
    annotated.sort_unstable();
    assert_eq!(
        annotated,
        [(1, Some("good first issue".to_owned())), (2, None)]
    );
}

#[test]
fn discover_says_why_a_repo_lost_every_matching_issue_to_marks() {
    let h = harness("discover-all-forbidden", 50);
    {
        let mut store = h.store.lock().unwrap();
        // a/one: both matching issues carry the forbidden label.
        store
            .put_mark(&restricts("a/one", &["good first issue"]))
            .unwrap();
        // b/two: one forbidden, one skip-marked.
        store
            .put_mark(&restricts("b/two", &["help wanted"]))
            .unwrap();
    }
    let gfi = &["good first issue"][..];
    insert_issue(&h.db, "a/one", 1, "open", gfi, &[], 0, json!({}));
    insert_issue(
        &h.db,
        "a/one",
        2,
        "open",
        &["Good-First-Issue", "bug"],
        &[],
        0,
        json!({}),
    );
    insert_issue(
        &h.db,
        "b/two",
        3,
        "open",
        &["good first issue", "help wanted"],
        &[],
        0,
        json!({}),
    );
    insert_issue(&h.db, "b/two", 4, "open", gfi, &[], 0, json!({}));
    insert_issue_mark(&h.db, "b/two", 4, "skip", 0, None);
    // c/three: no policy mark, its only matching issue is skip-marked.
    insert_issue(&h.db, "c/three", 5, "open", gfi, &[], 0, json!({}));
    insert_issue_mark(&h.db, "c/three", 5, "skip", 0, None);
    // d/four: no matching issue at all.
    insert_issue(&h.db, "d/four", 6, "open", &["bug"], &[], 0, json!({}));

    let q = query();
    let repos = ["a/one", "b/two", "c/three", "d/four"];
    h.fixture.expect_get(
        search_path(&search_query(&q)),
        ApiResponse::json(200, &search_json(&repos)),
    );
    for repo in repos {
        h.fixture.expect_get(
            format!("/repos/{repo}"),
            ApiResponse::json(200, &repo_json(repo, false)),
        );
        h.fixture
            .expect_graphql(ApiResponse::json(200, &activity_json()));
    }

    let report = h.pipeline.discover(&q, Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.repos.is_empty());
    assert_eq!(report.excluded_forbidden_label, 3);
    assert_eq!(report.excluded_skipped, 2);
    let reasons: Vec<(String, Stage, String)> = report
        .excluded
        .iter()
        .map(|e| (e.repo.to_string(), e.stage, e.reason.clone()))
        .collect();
    assert_eq!(
        reasons,
        [
            (
                "a/one".to_owned(),
                Stage::Index,
                "every matching issue (2) carries a label the policy mark forbids for AI"
                    .to_owned()
            ),
            (
                "b/two".to_owned(),
                Stage::Index,
                "every matching issue (2) is excluded: 1 with a label the policy mark forbids for AI, 1 skip-marked"
                    .to_owned()
            ),
            (
                "c/three".to_owned(),
                Stage::Index,
                "every matching issue (1) is skip-marked".to_owned()
            ),
            (
                "d/four".to_owned(),
                Stage::Index,
                "no indexed open, unassigned issue labelled good first issue".to_owned()
            ),
        ]
    );
}

/// Returns a fixed sync report, as a sync stopped early or skipped would.
struct ScriptedIndexer(SyncReport);

impl IssueIndexer for ScriptedIndexer {
    fn sync(&self, repo: &RepoName, _mode: Freshness) -> anyhow::Result<SyncReport> {
        Ok(SyncReport {
            repo: repo.clone(),
            ..self.0.clone()
        })
    }

    fn issue(&self, _issue: &IssueRef, _mode: Freshness) -> anyhow::Result<IssueDetail> {
        Err(anyhow!("not used"))
    }

    fn issue_live(&self, _issue: &IssueRef, _live: LiveRead) -> anyhow::Result<Live<IssueDetail>> {
        Err(anyhow!("not used"))
    }
}

/// Runs discover over one repository with an indexed candidate issue, the
/// index sync answering with `sync`.
fn discover_with_sync(
    name: &str,
    sync: SyncReport,
) -> contrib_scout_core::discover::DiscoverReport {
    let h = harness(name, 50);
    let gateway = Gateway::new(h.fixture.clone(), HostPolicy::default(), Budget::new(50))
        .with_cache(h.store.clone())
        .with_sleep(Arc::new(|_| {}));
    let pipeline = Pipeline::new(Arc::new(gateway), h.store.clone(), Config::default())
        .with_indexer(Arc::new(ScriptedIndexer(sync)));
    insert_issue(
        &h.db,
        "a/one",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));
    let report = pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    report
}

fn sync_report() -> SyncReport {
    SyncReport::new(&"a/one".parse().unwrap())
}

/// Discover over a/one then c/two with every index sync cut short by a
/// request limit; a/one has a qualifying indexed issue when `indexed`. The
/// budget (3) covers the search and a/one's metadata and activity, so c/two
/// stops the run at its metadata stage.
fn discover_with_limited_sync(
    name: &str,
    indexed: bool,
) -> contrib_scout_core::discover::DiscoverReport {
    let h = harness(name, 3);
    let gateway = Gateway::new(h.fixture.clone(), HostPolicy::default(), Budget::new(3))
        .with_cache(h.store.clone())
        .with_sleep(Arc::new(|_| {}));
    let pipeline = Pipeline::new(Arc::new(gateway), h.store.clone(), Config::default())
        .with_indexer(Arc::new(ScriptedIndexer(limited_sync())));
    if indexed {
        insert_issue(
            &h.db,
            "a/one",
            1,
            "open",
            &["good first issue"],
            &[],
            0,
            json!({}),
        );
    }
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one", "c/two"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));
    let report = pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    report
}

/// A sync report as the indexer returns it when a request limit cut it short.
fn limited_sync() -> SyncReport {
    let mut sync = sync_report();
    sync.partial = true;
    sync.limit_reached = true;
    sync.warnings
        .push("sync stopped early: request budget exhausted".into());
    sync
}

#[test]
fn a_sync_cut_short_by_a_request_limit_leaves_an_empty_repository_unchecked() {
    // Already-indexed issues still qualify: a/one is listed, flagged partial.
    let report = discover_with_limited_sync("sync-limit-kept", true);
    assert!(report.partial);
    assert_eq!(report.repos.len(), 1);
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    let unchecked: Vec<String> = report.unchecked.iter().map(ToString::to_string).collect();
    assert_eq!(unchecked, ["c/two"]);

    // Nothing indexed yet: a/one is unchecked, not excluded as empty.
    let report = discover_with_limited_sync("sync-limit-empty", false);
    assert!(report.partial);
    assert!(report.repos.is_empty());
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    let unchecked: Vec<String> = report.unchecked.iter().map(ToString::to_string).collect();
    assert_eq!(unchecked, ["a/one", "c/two"]);
}

#[test]
fn a_limited_sync_does_not_stop_a_run_over_cached_repositories() {
    let h = harness("warm-limit", 50);
    for repo in ["a/one", "c/two"] {
        insert_issue(
            &h.db,
            repo,
            1,
            "open",
            &["good first issue"],
            &[],
            0,
            json!({}),
        );
    }
    let pipeline = |sync: SyncReport| {
        let gateway = Gateway::new(h.fixture.clone(), HostPolicy::default(), Budget::new(50))
            .with_cache(h.store.clone())
            .with_sleep(Arc::new(|_| {}));
        Pipeline::new(Arc::new(gateway), h.store.clone(), Config::default())
            .with_indexer(Arc::new(ScriptedIndexer(sync)))
    };
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one", "c/two"])),
    );
    for repo in ["a/one", "c/two"] {
        h.fixture.expect_get(
            format!("/repos/{repo}"),
            ApiResponse::json(200, &repo_json(repo, false)),
        );
        h.fixture
            .expect_graphql(ApiResponse::json(200, &activity_json()));
    }
    let first = pipeline(sync_report())
        .discover(&query(), Freshness::Default)
        .unwrap();
    h.fixture.assert_drained();
    assert_eq!(first.repos.len(), 2);

    // Second run: search, profiles and activity cached; every index sync is
    // cut short by a limit. Both repositories are still listed from the index.
    let second = pipeline(limited_sync())
        .discover(&query(), Freshness::Default)
        .unwrap();
    assert_eq!(h.fixture.request_count(), 5, "nothing new was fetched");
    assert_eq!(second.repos.len(), 2, "cached repositories still listed");
    assert!(second.partial);
    assert!(second.unchecked.is_empty(), "{:?}", second.unchecked);
}

#[test]
fn a_partial_index_sync_marks_discover_partial_with_its_warnings() {
    let mut sync = sync_report();
    sync.partial = true;
    sync.warnings
        .push("sync of a/one stopped early: request budget exhausted".into());
    let report = discover_with_sync("sync-partial", sync);
    // Candidates from the half-synced index are still listed, flagged.
    assert_eq!(report.repos.len(), 1);
    assert!(report.partial);
    assert_eq!(
        report.warnings,
        ["sync of a/one stopped early: request budget exhausted"]
    );
}

#[test]
fn a_partial_index_sync_without_warnings_still_explains_itself() {
    let mut sync = sync_report();
    sync.partial = true;
    let report = discover_with_sync("sync-partial-silent", sync);
    assert_eq!(report.repos.len(), 1);
    assert!(report.partial);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].contains("a/one"),
        "{:?}",
        report.warnings
    );
}

#[test]
fn a_locked_index_sync_marks_discover_partial() {
    let mut sync = sync_report();
    sync.skipped = Some(SyncSkip::Locked);
    sync.warnings
        .push("another agent is syncing a/one; skipped".into());
    let report = discover_with_sync("sync-locked", sync);
    assert_eq!(report.repos.len(), 1);
    assert!(report.partial);
    assert_eq!(report.warnings, ["another agent is syncing a/one; skipped"]);
}

#[test]
fn a_fresh_or_offline_index_skip_is_not_partial() {
    for (name, skip) in [
        ("sync-fresh", SyncSkip::Fresh),
        ("sync-offline", SyncSkip::Offline),
    ] {
        let mut sync = sync_report();
        sync.skipped = Some(skip);
        let report = discover_with_sync(name, sync);
        assert_eq!(report.repos.len(), 1);
        assert!(!report.partial, "{skip:?}: {:?}", report.warnings);
        assert!(report.warnings.is_empty(), "{skip:?}");
    }
}

// --- assigned issues ---

#[test]
fn candidates_count_assigned_issues_first_and_within_scope() {
    let h = harness("assigned", 50);
    {
        let mut store = h.store.lock().unwrap();
        store.put_mark(&mark("b/banned", Stance::Bans)).unwrap();
        store
            .put_mark(&restricts("c/forbids", &["good first issue"]))
            .unwrap();
    }
    let gfi = &["good first issue"][..];
    let someone = &["someone"][..];
    insert_issue(&h.db, "a/one", 1, "open", gfi, &[], 0, json!({}));
    insert_issue(&h.db, "a/one", 2, "open", gfi, someone, 0, json!({}));
    // Assigned and also skip-marked, banned or forbidden: counted as assigned only.
    insert_issue(&h.db, "a/one", 3, "open", gfi, someone, 0, json!({}));
    insert_issue_mark(&h.db, "a/one", 3, "skip", 0, None);
    insert_issue(&h.db, "b/banned", 4, "open", gfi, someone, 0, json!({}));
    insert_issue(&h.db, "c/forbids", 5, "open", gfi, someone, 0, json!({}));
    // Outside every scope: closed, a pull request.
    insert_issue(&h.db, "a/one", 6, "closed", gfi, someone, 0, json!({}));
    insert_issue(
        &h.db,
        "a/one",
        7,
        "open",
        gfi,
        someone,
        0,
        json!({"pull_request": {"url": "x"}}),
    );
    // Assigned, labelled differently.
    insert_issue(&h.db, "a/one", 8, "open", &["bug"], someone, 0, json!({}));

    let run = |query: CandidateQuery| {
        h.pipeline
            .candidates(&CandidateQuery { limit: 20, ..query })
            .unwrap()
    };

    let report = run(CandidateQuery::default());
    assert_eq!(numbers_of(&report), [1]);
    assert_eq!(report.excluded_assigned, 5);
    assert_eq!(report.excluded_marked, 0);
    assert_eq!(report.excluded_forbidden_label, 0);
    assert_eq!(report.excluded_skipped, 0);
    assert_eq!(report.excluded_claimed, 0);
    let reminded: Vec<String> = report
        .reminders
        .iter()
        .map(|r| r.repo.to_string())
        .collect();
    assert_eq!(reminded, ["a/one"], "assigned issues add no reminder");
    let data = serde_json::to_value(&report).unwrap();
    assert_eq!(data["excluded_assigned"], 5);

    // --repo and --label narrow the count.
    let one = run(CandidateQuery {
        repos: vec!["A/One".parse().unwrap()],
        ..CandidateQuery::default()
    });
    assert_eq!(one.excluded_assigned, 3);
    let gfi_only = run(CandidateQuery {
        repos: vec!["a/one".parse().unwrap()],
        labels: vec!["good first issue".into()],
        ..CandidateQuery::default()
    });
    assert_eq!(gfi_only.excluded_assigned, 2);
    let bug = run(CandidateQuery {
        labels: vec!["bug".into()],
        ..CandidateQuery::default()
    });
    assert_eq!(bug.excluded_assigned, 1);
    assert!(bug.candidates.is_empty());

    // Taken before --min-score; --include-marked and --include-claimed never list them.
    let strict = run(CandidateQuery {
        min_score: Some(100.0),
        ..CandidateQuery::default()
    });
    assert!(strict.candidates.is_empty());
    assert_eq!(strict.excluded_assigned, 5);
    let all = run(CandidateQuery {
        include_marked: true,
        include_claimed: true,
        ..CandidateQuery::default()
    });
    assert_eq!(numbers_of(&all), [1]);
    assert_eq!(all.excluded_assigned, 5);

    // --lang filters before the count: without a cached profile there is no language.
    let rust = run(CandidateQuery {
        language: Some("rust".into()),
        ..CandidateQuery::default()
    });
    assert_eq!(rust.excluded_assigned, 0);
    assert_eq!(h.fixture.request_count(), 0);
}

#[test]
fn discover_counts_assigned_issues_of_kept_repositories() {
    let h = harness("discover-assigned", 50);
    let gfi = &["good first issue"][..];
    let someone = &["someone"][..];
    insert_issue(&h.db, "a/one", 1, "open", gfi, &[], 0, json!({}));
    insert_issue(&h.db, "a/one", 2, "open", gfi, someone, 0, json!({}));
    insert_issue(&h.db, "a/one", 3, "open", &["bug"], someone, 0, json!({}));
    // Not in the search results, so not counted.
    insert_issue(&h.db, "z/other", 4, "open", gfi, someone, 0, json!({}));
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));

    let report = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert_eq!(report.repos.len(), 1);
    let numbers: Vec<u64> = report.repos[0]
        .candidates
        .iter()
        .map(|c| c.issue.issue.number)
        .collect();
    assert_eq!(numbers, [1]);
    assert_eq!(report.excluded_assigned, 1);
    assert_eq!(
        serde_json::to_value(&report).unwrap()["excluded_assigned"],
        1
    );
}

// --- offline ---

/// A pipeline whose index sync answers with `sync`, over the harness's store and fixture.
fn pipeline_with_sync(h: &Harness, sync: SyncReport) -> Pipeline {
    let gateway = Gateway::new(h.fixture.clone(), HostPolicy::default(), Budget::new(50))
        .with_cache(h.store.clone())
        .with_sleep(Arc::new(|_| {}));
    Pipeline::new(Arc::new(gateway), h.store.clone(), Config::default())
        .with_indexer(Arc::new(ScriptedIndexer(sync)))
}

#[test]
fn offline_discover_leaves_repositories_with_nothing_cached_unchecked() {
    let h = harness("offline-unchecked", 50);
    // Online first, over c/two and d/three only: their metadata and activity
    // are cached; a/one is never fetched.
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["c/two", "d/three"])),
    );
    for repo in ["c/two", "d/three"] {
        h.fixture.expect_get(
            format!("/repos/{repo}"),
            ApiResponse::json(200, &repo_json(repo, false)),
        );
        h.fixture
            .expect_graphql(ApiResponse::json(200, &activity_json()));
    }
    h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    // The cached search run now also lists a/one, which nothing else caches.
    let q = search_query(&query());
    h.store
        .lock()
        .unwrap()
        .save_discover_run(
            &contrib_scout_core::store::DiscoverRun {
                query_key: format!("issues:{q}"),
                query: q.clone(),
                params: json!({}),
                repos: ["a/one", "c/two", "d/three"]
                    .iter()
                    .map(|r| r.parse().unwrap())
                    .collect(),
            },
            Utc::now(),
        )
        .unwrap();
    // d/three has an indexed issue; c/two was never indexed.
    insert_issue(
        &h.db,
        "d/three",
        1,
        "open",
        &["good first issue"],
        &[],
        0,
        json!({}),
    );
    let mut offline = sync_report();
    offline.skipped = Some(SyncSkip::Offline);
    let pipeline = pipeline_with_sync(&h, offline);

    let report = pipeline.discover(&query(), Freshness::Offline).unwrap();
    assert_eq!(h.fixture.request_count(), 5, "offline sends nothing");
    let unchecked: Vec<String> = report.unchecked.iter().map(ToString::to_string).collect();
    assert_eq!(unchecked, ["a/one", "c/two"], "{report:?}");
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    let listed: Vec<String> = report
        .repos
        .iter()
        .map(|r| r.profile.repo.to_string())
        .collect();
    assert_eq!(listed, ["d/three"]);
    assert!(report.partial);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].starts_with("2 repositories were not checked: --offline"),
        "{:?}",
        report.warnings
    );
}

/// Offline discover over a/one (metadata cached, no qualifying indexed
/// issue) after its index recorded `state`.
fn offline_over_an_empty_index(name: &str, state: SyncState) -> DiscoverReport {
    let h = harness(name, 50);
    let mut offline = sync_report();
    offline.skipped = Some(SyncSkip::Offline);
    offline.watermark = state.since;
    let pipeline = pipeline_with_sync(&h, offline);
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));
    pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    h.store
        .lock()
        .unwrap()
        .save_sync_state(&"a/one".parse().unwrap(), &state)
        .unwrap();
    pipeline.discover(&query(), Freshness::Offline).unwrap()
}

#[test]
fn offline_an_empty_index_is_excluded_only_after_a_completed_pass() {
    let hour_ago = Utc::now() - TimeDelta::hours(1);
    // A completed pass with no matching issue is a real answer, offline or not.
    let report = offline_over_an_empty_index(
        "offline-indexed-empty",
        SyncState {
            since: Some(hour_ago),
            last_full_at: Some(hour_ago),
            last_sync_at: Some(hour_ago),
            ..SyncState::default()
        },
    );
    assert!(report.unchecked.is_empty(), "{:?}", report.unchecked);
    assert_eq!(report.excluded.len(), 1, "{:?}", report.excluded);
    assert_eq!(report.excluded[0].stage, Stage::Index);
    assert!(!report.partial, "{:?}", report.warnings);

    // An interrupted first pass sets the watermark but never completed.
    let report = offline_over_an_empty_index(
        "offline-interrupted-pass",
        SyncState {
            since: Some(hour_ago),
            last_full_at: None,
            last_sync_at: Some(hour_ago),
            partial: true,
            ..SyncState::default()
        },
    );
    let unchecked: Vec<String> = report.unchecked.iter().map(ToString::to_string).collect();
    assert_eq!(unchecked, ["a/one"], "{report:?}");
    assert!(report.excluded.is_empty(), "{:?}", report.excluded);
    assert!(report.partial);
}

#[test]
fn offline_a_cached_404_is_still_excluded_not_unchecked() {
    let h = harness("offline-cached-404", 50);
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/gone"])),
    );
    h.fixture.expect_get(
        "/repos/a/gone",
        ApiResponse::json(404, &json!({"message": "Not Found"})),
    );
    let online = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert_eq!(online.excluded.len(), 1, "{:?}", online.excluded);

    let report = h.pipeline.discover(&query(), Freshness::Offline).unwrap();
    assert_eq!(h.fixture.request_count(), 2, "offline sends nothing");
    assert!(report.unchecked.is_empty(), "{:?}", report.unchecked);
    assert_eq!(report.excluded.len(), 1, "{:?}", report.excluded);
    assert_eq!(report.excluded[0].stage, Stage::Metadata);
    assert!(
        report.warnings.iter().all(|w| !w.contains("not checked")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn the_spread_key_is_pinned_and_case_insensitive() {
    use contrib_scout_core::discover::spread_key;
    let key =
        |agent: &str, issue: &str| spread_key(&agent.parse().unwrap(), &issue.parse().unwrap());
    // Fixed constants: these values must never change between versions.
    assert_eq!(key("agent-a", "o/r#1"), 0xa43b_c7b4_9c32_296e);
    assert_eq!(key("AGENT-A", "O/R#1"), key("agent-a", "o/r#1"));
    assert_ne!(key("agent-b", "o/r#1"), key("agent-a", "o/r#1"));
}

fn repo_mark(repo: &str, verdict: RepoVerdict, note: &str) -> RepoMark {
    RepoMark::new(
        repo.parse().unwrap(),
        verdict,
        note,
        &"agent-a".parse().unwrap(),
        Utc::now(),
    )
    .unwrap()
}

#[test]
fn discover_drops_skip_marked_repositories_before_any_request() {
    let h = harness("discover-repo-skip", 50);
    {
        let mut store = h.store.lock().unwrap();
        store
            .put_repo_mark(&repo_mark("b/skipped", RepoVerdict::Skip, "no tests"))
            .unwrap();
        store
            .put_repo_mark(&repo_mark("a/one", RepoVerdict::Good, "kind reviews"))
            .unwrap();
    }
    let gfi = &["good first issue"][..];
    insert_issue(&h.db, "a/one", 1, "open", gfi, &[], 0, json!({}));
    insert_issue(&h.db, "b/skipped", 2, "open", gfi, &[], 0, json!({}));
    h.fixture.expect_get(
        search_path(&search_query(&query())),
        ApiResponse::json(200, &search_json(&["a/one", "b/skipped"])),
    );
    h.fixture.expect_get(
        "/repos/a/one",
        ApiResponse::json(200, &repo_json("a/one", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));

    let report = h.pipeline.discover(&query(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    let sent = paths(&h.fixture);
    assert!(sent.iter().all(|p| !p.contains("skipped")), "{sent:?}");
    assert_eq!(*h.indexer.synced.lock().unwrap(), ["a/one"]);
    assert_eq!(report.excluded_repo_skipped, 1);
    assert_eq!(report.excluded_marked, 0);
    let excluded: Vec<(String, Stage, String)> = report
        .excluded
        .iter()
        .map(|e| (e.repo.to_string(), e.stage, e.reason.clone()))
        .collect();
    assert_eq!(
        excluded,
        [(
            "b/skipped".to_owned(),
            Stage::PolicyMark,
            "marked skip: no tests".to_owned()
        )]
    );
    assert_eq!(report.repos.len(), 1);
    let candidate = &report.repos[0].candidates[0];
    assert_eq!(
        candidate.repo_mark.as_ref().map(|m| m.verdict),
        Some(RepoVerdict::Good)
    );

    // With include_marked the skip repository is evaluated like any other.
    let q = DiscoverQuery {
        include_marked: true,
        ..query()
    };
    h.fixture.expect_get(
        "/repos/b/skipped",
        ApiResponse::json(200, &repo_json("b/skipped", false)),
    );
    h.fixture
        .expect_graphql(ApiResponse::json(200, &activity_json()));
    let all = h.pipeline.discover(&q, Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert_eq!(all.excluded_repo_skipped, 0);
    assert!(all.excluded.is_empty(), "{:?}", all.excluded);
    let skipped = all
        .repos
        .iter()
        .find(|r| r.profile.repo.to_string() == "b/skipped")
        .unwrap();
    assert_eq!(
        skipped.candidates[0].repo_mark.as_ref().map(|m| m.verdict),
        Some(RepoVerdict::Skip)
    );
}
