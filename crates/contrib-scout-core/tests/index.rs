//! Issue index sync and issue details, FixtureTransport only (§7, §13).

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use contrib_scout_core::config::Config;
use contrib_scout_core::gateway::{Budget, Gateway, HostPolicy};
use contrib_scout_core::index::{parse_issue_row, GitHubIndexer, IssueIndexer, SyncSkip};
use contrib_scout_core::issue_marks::{mark_issue, IssueVerdict, NewIssueMark};
use contrib_scout_core::store::issues::GONE_STATE;
use contrib_scout_core::store::{
    scope_slot, CachedResponse, IssueFilter, SharedStore, Store, SyncState,
};
use contrib_scout_core::transport::fixture::Recorded;
use contrib_scout_core::transport::{ApiResponse, FixtureTransport};
use contrib_scout_core::{Freshness, IssueRef, RepoName, ScoutError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const FIRST: &str = "/repos/o/r/issues?state=open&sort=updated&direction=asc&per_page=100";

struct Harness {
    fixture: Arc<FixtureTransport>,
    store: SharedStore,
    indexer: GitHubIndexer,
}

fn harness_on(store: SharedStore, budget: u32, config: Config) -> Harness {
    let fixture = Arc::new(FixtureTransport::new());
    let policy = HostPolicy {
        max_attempts: 1,
        ..HostPolicy::default()
    };
    let gateway = Gateway::new(fixture.clone(), policy, Budget::new(budget))
        .with_cache(store.clone())
        .with_sleep(Arc::new(|_| {}));
    let indexer = GitHubIndexer::new(Arc::new(gateway), store.clone(), config);
    Harness {
        fixture,
        store,
        indexer,
    }
}

fn harness(budget: u32) -> Harness {
    harness_on(Store::memory().unwrap().shared(), budget, Config::default())
}

fn repo() -> RepoName {
    "o/r".parse().unwrap()
}

fn issue_ref(number: u64) -> IssueRef {
    IssueRef::new(repo(), number)
}

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 20, hour, minute, 0).unwrap()
}

fn iso(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn issue(number: u64, updated: DateTime<Utc>, state: &str, comments: u32) -> Value {
    json!({
        "number": number,
        "title": format!("Issue {number}"),
        "state": state,
        "labels": [{"name": "bug"}],
        "assignees": [],
        "assignee": null,
        "comments": comments,
        "created_at": "2026-11-01T00:00:00Z",
        "updated_at": iso(updated),
        "user": {"login": "reporter"},
        "body": format!("Body of {number}"),
        "html_url": format!("https://github.com/o/r/issues/{number}"),
    })
}

fn pull(number: u64, updated: DateTime<Utc>) -> Value {
    let mut value = issue(number, updated, "open", 0);
    value["pull_request"] = json!({"url": "https://api.github.com/repos/o/r/pulls/2"});
    value
}

fn page(items: Vec<Value>, next: Option<&str>) -> ApiResponse {
    let response = ApiResponse::json(200, &Value::Array(items));
    match next {
        Some(next) => response.header(
            "link",
            &format!("<{next}>; rel=\"next\", <{next}>; rel=\"last\""),
        ),
        None => response,
    }
}

fn paths(fixture: &FixtureTransport) -> Vec<String> {
    fixture
        .requests()
        .iter()
        .filter_map(Recorded::path)
        .map(str::to_owned)
        .collect()
}

#[test]
fn first_sync_paginates_skips_prs_and_stores() {
    let h = harness(10);
    let second = "https://api.github.com/repositories/1/issues?state=open&sort=updated&direction=asc&per_page=100&page=2";
    h.fixture.expect_get(
        FIRST,
        page(
            vec![issue(1, at(1, 0), "open", 0), pull(2, at(2, 0))],
            Some(second),
        ),
    );
    // Keyset paging: page 1 again, from the newest `updated_at` seen; the
    // inclusive `since` returns the PR at 02:00 again, which is not recounted.
    h.fixture.expect_get(
        format!("{FIRST}&since=2026-11-20T02:00:00Z"),
        page(
            vec![pull(2, at(2, 0)), issue(3, at(3, 0), "open", 4)],
            Some(second),
        ),
    );
    h.fixture.expect_get(
        format!("{FIRST}&since=2026-11-20T03:00:00Z"),
        page(vec![issue(3, at(3, 0), "open", 4)], None),
    );

    let before = Utc::now();
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.first_pass && !report.partial);
    assert_eq!(report.since, None);
    assert_eq!((report.new_issues, report.updated), (2, 2));
    assert_eq!(
        (report.skipped_prs, report.pages, report.requests),
        (1, 3, 3)
    );
    assert_eq!(report.unchanged, 0, "re-listed items are deduplicated");
    assert_eq!(report.new_refs, [issue_ref(1), issue_ref(3)]);
    assert!(!report.new_refs_truncated);

    let store = h.store.lock().unwrap();
    let row = store.issue(&issue_ref(3)).unwrap().unwrap().data;
    assert_eq!(row.comments, 4);
    assert_eq!(row.labels, ["bug"]);
    assert!(
        store.issue(&issue_ref(2)).unwrap().is_none(),
        "PRs are not indexed"
    );
    let state = store.sync_state(&repo()).unwrap();
    assert!(!state.partial);
    assert!(state.last_full_at.is_some());
    // Watermark = when the pass started, not the newest updated_at.
    let since = state.since.unwrap();
    assert!(since >= before - TimeDelta::seconds(1) && since <= Utc::now());
    let open = store
        .query_issues(&IssueFilter {
            open_only: true,
            ..IssueFilter::default()
        })
        .unwrap();
    assert_eq!(open.len(), 2);
}

#[test]
fn second_sync_within_ttl_sends_nothing_and_offline_never_does() {
    let h = harness(10);
    h.fixture
        .expect_get(FIRST, page(vec![issue(1, at(1, 0), "open", 0)], None));
    h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert_eq!(h.fixture.request_count(), 1);

    let again = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert_eq!(again.skipped, Some(SyncSkip::Fresh));
    assert_eq!((again.requests, again.updated), (0, 0));
    let offline = h.indexer.sync(&repo(), Freshness::Offline).unwrap();
    assert_eq!(offline.skipped, Some(SyncSkip::Offline));
    assert_eq!(h.fixture.request_count(), 1);
}

#[test]
fn incremental_sync_sends_since_with_overlap_and_upserts_changes() {
    let h = harness(10);
    let watermark = at(10, 0);
    {
        let mut store = h.store.lock().unwrap();
        let rows = [
            issue(1, at(1, 0), "open", 0),
            issue(5, at(9, 55), "open", 1),
        ];
        let rows: Vec<_> = rows
            .iter()
            .map(|raw| {
                (
                    contrib_scout_core::index::parse_issue_row(&repo(), raw, at(10, 0)).unwrap(),
                    raw.clone(),
                )
            })
            .collect();
        store.save_issues(&rows).unwrap();
        store
            .save_sync_state(
                &repo(),
                &SyncState {
                    since: Some(watermark),
                    last_full_at: Some(at(0, 0)),
                    last_sync_at: Some(at(10, 0)),
                    ..SyncState::default()
                },
            )
            .unwrap();
    }
    // Default overlap is 10 minutes; later passes list every state.
    let path = "/repos/o/r/issues?state=all&sort=updated&direction=asc&per_page=100&since=2026-11-20T09:50:00Z";
    h.fixture.expect_get(
        path,
        page(
            vec![
                issue(5, at(9, 55), "open", 1),    // overlap: unchanged
                issue(1, at(10, 30), "closed", 2), // closed since
                issue(7, at(10, 40), "open", 0),   // new
            ],
            None,
        ),
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(!report.first_pass);
    assert_eq!(report.since, Some(at(9, 50)));
    assert_eq!(
        (report.new_issues, report.updated, report.unchanged),
        (1, 2, 1)
    );
    assert_eq!(report.new_refs, [issue_ref(7)], "only refs first seen");
    assert!(!report.new_refs_truncated);
    assert!(report.has_changes());

    let store = h.store.lock().unwrap();
    let row = store.issue(&issue_ref(1)).unwrap().unwrap().data;
    assert_eq!(row.state.as_str(), "closed");
    assert_eq!(row.comments, 2);
    let state = store.sync_state(&repo()).unwrap();
    assert_eq!(state.last_full_at, Some(at(0, 0)));
    assert!(state.since.unwrap() > watermark);
}

#[test]
fn new_refs_are_capped_and_flagged_truncated() {
    let h = harness(10);
    let items: Vec<Value> = (1..=101)
        .map(|n| {
            issue(
                n,
                at(1, 0) + TimeDelta::seconds(i64::try_from(n).unwrap()),
                "open",
                0,
            )
        })
        .collect();
    h.fixture.expect_get(FIRST, page(items, None));
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert_eq!(report.new_issues, 101);
    assert_eq!(report.new_refs.len(), 100);
    assert_eq!(report.new_refs[0], issue_ref(1));
    assert!(report.new_refs_truncated);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["new_refs"][0], "o/r#1");
    assert_eq!(json["new_refs_truncated"], true);
}

#[test]
fn overlap_never_regresses_a_newer_row() {
    let h = harness(10);
    let mut store = h.store.lock().unwrap();
    let newer = issue(1, at(12, 0), "closed", 3);
    let older = issue(1, at(11, 0), "open", 1);
    let row = |raw: &Value| {
        (
            contrib_scout_core::index::parse_issue_row(&repo(), raw, Utc::now()).unwrap(),
            raw.clone(),
        )
    };
    assert_eq!(store.save_issues(&[row(&newer)]).unwrap().new, 1);
    assert_eq!(store.save_issues(&[row(&older)]).unwrap().unchanged, 1);
    let stored = store.issue(&issue_ref(1)).unwrap().unwrap().data;
    assert_eq!(stored.updated_at, at(12, 0));
}

#[test]
fn budget_exhaustion_is_partial_and_the_next_run_resumes() {
    let store = Store::memory().unwrap().shared();
    let h = harness_on(store.clone(), 1, Config::default());
    let second = "https://api.github.com/repositories/1/issues?state=open&page=2";
    h.fixture.expect_get(
        FIRST,
        page(
            vec![issue(1, at(1, 0), "open", 0), issue(2, at(2, 0), "open", 0)],
            Some(second),
        ),
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert!(report.partial);
    assert!(report.limit_reached, "the budget is a request limit");
    assert_eq!(report.new_issues, 2);
    assert_eq!(report.watermark, Some(at(2, 0)));
    assert!(
        report.warnings[0].contains("budget"),
        "{:?}",
        report.warnings
    );
    h.fixture.assert_drained();
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert!(state.partial && state.last_full_at.is_none());
    let first_started = state.pass_started_at.unwrap();

    // A partial index ignores the TTL and resumes from the stored watermark.
    let h = harness_on(store.clone(), 10, Config::default());
    let resume = format!("{FIRST}&since=2026-11-20T01:50:00Z");
    h.fixture.expect_get(
        resume.as_str(),
        page(
            vec![issue(2, at(2, 0), "open", 0), issue(3, at(3, 0), "open", 0)],
            None,
        ),
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial && report.first_pass);
    assert!(!report.limit_reached);
    assert_eq!((report.new_issues, report.unchanged), (1, 1));
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert!(!state.partial);
    assert!(state.last_full_at.is_some());
    // The completed pass's watermark is the start of its first (interrupted) run.
    assert_eq!(state.since, Some(first_started));
}

#[test]
fn unsafe_listing_link_is_refused() {
    let h = harness(10);
    let evil = "https://evil.example.com/repos/o/r/issues?page=2";
    h.fixture
        .expect_get(FIRST, page(vec![issue(1, at(1, 0), "open", 0)], Some(evil)));
    // No progress past 01:00, so the `Link` page would be followed: refused.
    h.fixture.expect_get(
        format!("{FIRST}&since=2026-11-20T01:00:00Z"),
        page(vec![issue(1, at(1, 0), "open", 0)], Some(evil)),
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert!(report.partial);
    assert!(
        !report.limit_reached,
        "a refused link is not a request limit"
    );
    assert_eq!(h.fixture.request_count(), 2);
}

/// Seeds an incremental state: watermark 10:00, full pass done at 00:00.
fn seed_incremental(h: &Harness) {
    h.store
        .lock()
        .unwrap()
        .save_sync_state(
            &repo(),
            &SyncState {
                since: Some(at(10, 0)),
                last_full_at: Some(at(0, 0)),
                last_sync_at: Some(at(10, 0)),
                ..SyncState::default()
            },
        )
        .unwrap();
}

const ALL_SINCE: &str =
    "/repos/o/r/issues?state=all&sort=updated&direction=asc&per_page=100&since=";

#[test]
fn mid_pass_update_cannot_skip_an_item() {
    // Issues 1..4 updated at 10:01..10:04, two per page for brevity. While
    // the pass reads page 1 (issues 1, 2), issue 1 is updated at 10:30 and
    // moves to the end: by page number, page 2 would now be [4, 1] and
    // issue 3 would be skipped for good. Keyset paging asks for "updated at
    // or after 10:02" instead and sees every item.
    let h = harness(10);
    seed_incremental(&h);
    let page2 = "https://api.github.com/repositories/1/issues?state=all&page=2";
    h.fixture.expect_get(
        format!("{ALL_SINCE}2026-11-20T09:50:00Z"),
        page(
            vec![
                issue(1, at(10, 1), "open", 0),
                issue(2, at(10, 2), "open", 0),
            ],
            Some(page2),
        ),
    );
    h.fixture.expect_get(
        format!("{ALL_SINCE}2026-11-20T10:02:00Z"),
        page(
            vec![
                issue(2, at(10, 2), "open", 0),
                issue(3, at(10, 3), "open", 0),
                issue(4, at(10, 4), "open", 0),
                issue(1, at(10, 30), "closed", 1),
            ],
            None,
        ),
    );
    let before = Utc::now();
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    assert_eq!(
        (report.new_issues, report.updated, report.unchanged),
        (4, 5, 0)
    );
    let store = h.store.lock().unwrap();
    let one = store.issue(&issue_ref(1)).unwrap().unwrap().data;
    assert_eq!(one.state.as_str(), "closed");
    for n in 1..=4 {
        assert!(store.issue(&issue_ref(n)).unwrap().is_some(), "issue {n}");
    }
    let state = store.sync_state(&repo()).unwrap();
    assert!(state.since.unwrap() >= before - TimeDelta::seconds(1));
}

const CLUSTER_PAGE2: &str =
    "https://api.github.com/repositories/1/issues?state=all&since=2026-11-20T09:50:00Z&page=2";

/// Page 1 of `since=09:50` holds only items at 09:50 itself (no keyset
/// progress), so the pass follows `Link` to [`CLUSTER_PAGE2`].
fn script_cluster(h: &Harness, cluster: [u64; 2], page2: Vec<Value>) {
    h.fixture.expect_get(
        format!("{ALL_SINCE}2026-11-20T09:50:00Z"),
        page(
            cluster
                .iter()
                .map(|&n| issue(n, at(9, 50), "open", 0))
                .collect(),
            Some(CLUSTER_PAGE2),
        ),
    );
    h.fixture.expect_get(CLUSTER_PAGE2, page(page2, None));
}

#[test]
fn a_full_page_at_one_timestamp_follows_link_and_advances_when_nothing_moved() {
    let h = harness(10);
    seed_incremental(&h);
    script_cluster(&h, [5, 6], vec![issue(7, at(10, 30), "open", 0)]);
    let before = Utc::now();
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    assert_eq!(report.new_issues, 3);
    // Page numbers only skip an item when the listing shifts mid-pass. An
    // update shifts it and the updated item comes back at the end; nothing
    // came back, so the pass covered everything and the watermark advances
    // (pinning it would re-list the cluster on every later pass, forever).
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert!(!state.partial);
    assert!(state.since.unwrap() >= before - TimeDelta::seconds(1));
    assert!(report.watermark.unwrap() >= before);
}

#[test]
fn a_capped_pass_that_saw_an_item_move_keeps_the_watermark_and_the_next_pass_advances() {
    let h = harness(10);
    seed_incremental(&h);
    // Issue 5 is updated while the pass pages by number: it comes back at
    // the end, and the item that slid onto page 1 may have been skipped.
    script_cluster(
        &h,
        [5, 6],
        vec![
            issue(7, at(10, 30), "open", 0),
            issue(5, at(10, 45), "closed", 1),
        ],
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    assert_eq!(report.watermark, Some(at(10, 0)), "pinned");
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert!(!state.partial);
    assert_eq!(state.since, Some(at(10, 0)));

    // The next pass re-reads the cluster (here issue 8 had slid onto page 1)
    // and, with nothing moving this time, advances.
    script_cluster(
        &h,
        [6, 8],
        vec![
            issue(7, at(10, 30), "open", 0),
            issue(5, at(10, 45), "closed", 1),
        ],
    );
    let before = Utc::now();
    let report = h.indexer.sync(&repo(), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    assert_eq!(report.since, Some(at(9, 50)));
    assert_eq!(report.new_issues, 1, "issue 8");
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert!(state.since.unwrap() >= before - TimeDelta::seconds(1));
    assert!(h
        .store
        .lock()
        .unwrap()
        .issue(&issue_ref(8))
        .unwrap()
        .is_some());
}

#[test]
fn a_capped_first_pass_pins_to_the_cluster_and_the_next_pass_advances() {
    let h = harness(10);
    let page2 = "https://api.github.com/repositories/1/issues?state=open&page=2";
    let cluster = || vec![issue(1, at(1, 0), "open", 0), issue(2, at(1, 0), "open", 0)];
    h.fixture.expect_get(FIRST, page(cluster(), Some(page2)));
    h.fixture.expect_get(
        format!("{FIRST}&since=2026-11-20T01:00:00Z"),
        page(cluster(), Some(page2)),
    );
    h.fixture
        .expect_get(page2, page(vec![issue(3, at(2, 0), "open", 0)], None));
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.first_pass && !report.partial);
    // `state=open`: an issue closed mid-pass leaves the listing without
    // coming back, so a capped first pass always pins to the cluster time.
    assert_eq!(report.watermark, Some(at(1, 0)));

    let all = |since: &str| format!("{ALL_SINCE}{since}");
    let page2 = "https://api.github.com/repositories/1/issues?state=all&page=2";
    h.fixture
        .expect_get(all("2026-11-20T00:50:00Z"), page(cluster(), Some(page2)));
    h.fixture
        .expect_get(all("2026-11-20T01:00:00Z"), page(cluster(), Some(page2)));
    h.fixture
        .expect_get(page2, page(vec![issue(3, at(2, 0), "open", 0)], None));
    let before = Utc::now();
    let report = h.indexer.sync(&repo(), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();
    assert!(!report.first_pass && !report.partial);
    assert!(report.watermark.unwrap() >= before - TimeDelta::seconds(1));
}

#[test]
fn a_capped_pass_stopped_early_keeps_the_pin() {
    let h = harness(1);
    seed_incremental(&h);
    h.fixture.expect_get(
        format!("{ALL_SINCE}2026-11-20T09:50:00Z"),
        page(
            vec![
                issue(5, at(9, 50), "open", 0),
                issue(6, at(9, 50), "open", 0),
            ],
            Some(CLUSTER_PAGE2),
        ),
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(report.partial);
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert!(state.partial);
    assert_eq!(state.since, Some(at(10, 0)));
}

#[test]
fn an_overlap_reaching_before_1970_lists_from_the_epoch() {
    // Both are accepted by config validation: the first overflows chrono's
    // date range, the second reaches back to the year 109.
    for overlap in ["1000000000d", "100000w"] {
        let config = Config {
            index_overlap: overlap.into(),
            ..Config::default()
        };
        config.validate().unwrap();
        let h = harness_on(Store::memory().unwrap().shared(), 10, config);
        seed_incremental(&h);
        h.fixture.expect_get(
            format!("{ALL_SINCE}1970-01-01T00:00:00Z"),
            page(vec![issue(1, at(1, 0), "open", 0)], None),
        );
        let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
        h.fixture.assert_drained();
        assert!(!report.partial, "{overlap}");
        assert_eq!(report.since, Some(DateTime::UNIX_EPOCH), "{overlap}");
        assert_eq!(report.new_issues, 1, "{overlap}");
    }
}

fn temp_db(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!(
            "{name}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ))
        .join("scout.db")
}

#[test]
fn waiting_for_another_syncer_does_not_hold_the_store_mutex() {
    let db = temp_db("sync-lock");
    let store = Store::open(&db).unwrap().shared();
    let h = harness_on(
        store.clone(),
        10,
        Config {
            lock_wait: "1s".into(),
            ..Config::default()
        },
    );
    // Another process holds the repository's sync lock.
    let other = Store::open(&db).unwrap();
    let held = other
        .lock_scope("sync o/r", std::time::Duration::ZERO)
        .unwrap();
    assert!(held.is_some());

    std::thread::scope(|scope| {
        let syncing = scope.spawn(|| h.indexer.sync(&repo(), Freshness::Default).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(150));
        // While the sync waits, this process can still use the store.
        let free = (0..30).any(|_| {
            let free = store.try_lock().is_ok();
            std::thread::sleep(std::time::Duration::from_millis(10));
            free
        });
        assert!(free, "the store mutex was held while waiting for the lock");
        let report = syncing.join().unwrap();
        assert_eq!(report.skipped, Some(SyncSkip::Locked));
    });
    assert_eq!(h.fixture.request_count(), 0);
    drop(held);
}

/// A repository other than `o/r` whose sync scope hashes to the same slot of
/// the shared `<db>.scope-NN.lock` pool (the only lock v0.2.0 and older take).
fn repo_in_the_same_slot() -> RepoName {
    let target = scope_slot(&format!("sync {}", repo().key()));
    (0..)
        .map(|i| format!("other/r{i}").parse::<RepoName>().unwrap())
        .find(|other| scope_slot(&format!("sync {}", other.key())) == target)
        .unwrap()
}

/// Locks `<db>.scope-NN.lock` for `scope` the way v0.2.0 and older do
/// (whole-file `fs2` lock, nothing recorded), standing in for an older binary.
fn lock_like_an_older_binary(store: &Store, scope: &str) -> std::fs::File {
    use fs2::FileExt;
    let mut name = store.path().unwrap().as_os_str().to_owned();
    name.push(format!(".scope-{:02}.lock", scope_slot(scope)));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(name)
        .unwrap();
    file.try_lock_exclusive().unwrap();
    file
}

#[test]
fn a_sync_of_an_unrelated_repo_in_the_same_lock_slot_does_not_skip() {
    let db = temp_db("sync-unrelated");
    let h = harness_on(
        Store::open(&db).unwrap().shared(),
        10,
        Config {
            lock_wait: "1s".into(),
            ..Config::default()
        },
    );
    // Another process syncs an unrelated repository for minutes.
    let other = Store::open(&db).unwrap();
    let unrelated = repo_in_the_same_slot();
    let held = other
        .lock_scope(
            &format!("sync {}", unrelated.key()),
            std::time::Duration::ZERO,
        )
        .unwrap();
    assert!(held.is_some());

    h.fixture
        .expect_get(FIRST, page(vec![issue(1, at(1, 0), "open", 0)], None));
    let started = std::time::Instant::now();
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert_eq!(report.skipped, None, "{:?}", report.warnings);
    assert_eq!(paths(&h.fixture), vec![FIRST.to_string()]);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(900),
        "waited {:?} for an unrelated sync",
        started.elapsed()
    );
    drop(held);
}

#[test]
fn an_older_binary_syncing_in_the_slot_still_makes_the_sync_skip() {
    let db = temp_db("sync-older-holds");
    let store = Store::open(&db).unwrap();
    let h = harness_on(
        Store::open(&db).unwrap().shared(),
        10,
        Config {
            lock_wait: "1s".into(),
            ..Config::default()
        },
    );
    // An older binary may be syncing this very repository: it only takes the
    // shared slot, so the sync must still back off.
    let older = lock_like_an_older_binary(&store, &format!("sync {}", repo().key()));
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    assert_eq!(report.skipped, Some(SyncSkip::Locked));
    assert_eq!(h.fixture.request_count(), 0);
    drop(older);
}

#[test]
fn a_sync_still_holds_the_shared_slot_for_older_binaries() {
    use fs2::FileExt;
    let db = temp_db("sync-holds-slot");
    let store = Store::open(&db).unwrap();
    let scope = format!("sync {}", repo().key());
    let held = store.lock_scope(&scope, std::time::Duration::ZERO).unwrap();
    assert!(held.is_some());
    // An older binary syncing the same repository sees the slot taken.
    let mut name = store.path().unwrap().as_os_str().to_owned();
    name.push(format!(".scope-{:02}.lock", scope_slot(&scope)));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&name)
        .unwrap();
    assert!(file.try_lock_exclusive().is_err());
    drop(held);
    assert!(file.try_lock_exclusive().is_ok());
}

#[test]
fn stored_index_json_keeps_a_body_excerpt_not_the_body() {
    let db = temp_db("index-body");
    let h = harness_on(Store::open(&db).unwrap().shared(), 10, Config::default());
    let mut long = issue(2, at(1, 0), "open", 0);
    long["body"] = json!(format!("Steps:\r\n\r\n1. run   it\n{}", "x".repeat(2000)));
    h.fixture
        .expect_get(FIRST, page(vec![issue(1, at(1, 0), "open", 0), long], None));
    h.indexer.sync(&repo(), Freshness::Default).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    let raw: String = conn
        .query_row("SELECT raw_json FROM issues WHERE number = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let raw: Value = serde_json::from_str(&raw).unwrap();
    assert!(raw.get("body").is_none(), "{raw}");
    assert_eq!(raw["number"], 1);
    assert_eq!(raw["title"], "Issue 1");

    // The excerpt is whitespace-collapsed and cut at 600 characters.
    let rows = h.store.lock().unwrap().open_issues(&[]).unwrap();
    let excerpt = |number: u64| {
        rows.iter()
            .find(|r| r.row.issue.number == number)
            .unwrap()
            .body_excerpt
            .clone()
    };
    assert_eq!(excerpt(1).as_deref(), Some("Body of 1"));
    let long = excerpt(2).unwrap();
    assert!(long.starts_with("Steps: 1. run it xxx"), "{long}");
    assert_eq!(long.chars().count(), 601, "{long}");
    assert!(long.ends_with('…'), "{long}");
}

#[test]
fn body_indexed_tells_a_blank_body_from_a_row_indexed_before_excerpts() {
    let db = temp_db("index-body-indexed");
    let h = harness_on(Store::open(&db).unwrap().shared(), 10, Config::default());
    let mut blank = issue(2, at(1, 0), "open", 0);
    blank["body"] = json!("   \n ");
    let mut null_body = issue(3, at(1, 0), "open", 0);
    null_body["body"] = Value::Null;
    h.fixture.expect_get(
        FIRST,
        page(vec![issue(1, at(1, 0), "open", 0), blank, null_body], None),
    );
    h.indexer.sync(&repo(), Freshness::Default).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    // A row written before excerpts existed: no `body` and no `body_excerpt`.
    conn.execute(
        "UPDATE issues SET raw_json = json_remove(raw_json, '$.body_excerpt') WHERE number = 1",
        [],
    )
    .unwrap();
    let rows = h.store.lock().unwrap().open_issues(&[]).unwrap();
    let get = |number: u64| rows.iter().find(|r| r.row.issue.number == number).unwrap();
    assert!(!get(1).body_indexed);
    assert_eq!(get(1).body_excerpt, None);
    for number in [2, 3] {
        assert!(get(number).body_indexed, "#{number}");
        assert_eq!(get(number).body_excerpt, None, "#{number}");
    }
}

// ---------------------------------------------------------------------------
// Full re-listing (`sync --full`)
// ---------------------------------------------------------------------------

/// `updated_at` of issue `n` in the full-listing tests: 01:00 plus `n` seconds.
fn tick(n: u64) -> DateTime<Utc> {
    at(1, 0) + TimeDelta::seconds(i64::try_from(n).unwrap())
}

fn open_issue(n: u64) -> Value {
    issue(n, tick(n), "open", 0)
}

const NEXT: &str = "https://api.github.com/repositories/1/issues?state=open&page=2";

fn full_from(since: u64) -> String {
    format!("{FIRST}&since={}", iso(tick(since)))
}

fn listing(numbers: std::ops::RangeInclusive<u64>, more: bool) -> ApiResponse {
    page(numbers.map(open_issue).collect(), more.then_some(NEXT))
}

/// Stores `numbers` as rows indexed before excerpts existed (no `body`, no
/// `body_excerpt`), with the incremental state of [`seed_incremental`].
fn seed_without_bodies(h: &Harness, numbers: std::ops::RangeInclusive<u64>) {
    let rows: Vec<_> = numbers
        .map(|n| {
            let mut raw = open_issue(n);
            raw.as_object_mut().unwrap().remove("body");
            (parse_issue_row(&repo(), &raw, at(9, 0)).unwrap(), raw)
        })
        .collect();
    h.store.lock().unwrap().save_issues(&rows).unwrap();
    seed_incremental(h);
}

fn indexed_bodies(h: &Harness) -> BTreeMap<u64, (bool, Option<String>)> {
    h.store
        .lock()
        .unwrap()
        .open_issues(&[])
        .unwrap()
        .into_iter()
        .map(|r| (r.row.issue.number, (r.body_indexed, r.body_excerpt)))
        .collect()
}

/// The state [`seed_incremental`] stores, which a full pass must not move.
fn assert_incremental_state_kept(state: &SyncState) {
    assert_eq!(state.since, Some(at(10, 0)), "watermark moved");
    assert_eq!(state.last_sync_at, Some(at(10, 0)), "TTL clock moved");
    assert!(!state.partial && state.pass_started_at.is_none());
}

#[test]
fn full_sync_of_250_items_takes_3_requests_fills_excerpts_and_keeps_since() {
    let h = harness(10);
    seed_without_bodies(&h, 1..=249);
    assert!(indexed_bodies(&h).values().all(|(indexed, _)| !indexed));
    // Keyset pages of 100; the inclusive `since` returns each boundary item.
    h.fixture.expect_get(FIRST, listing(1..=100, true));
    h.fixture
        .expect_get(full_from(100), listing(100..=199, true));
    h.fixture
        .expect_get(full_from(199), listing(199..=250, false));

    let before = Utc::now();
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.full && !report.first_pass && !report.partial);
    assert_eq!((report.requests, report.pages), (3, 3));
    assert_eq!(report.since, None, "a full pass starts without since");
    // Only #250 is new; every other row was listed again, not first seen.
    assert_eq!(report.new_refs, [issue_ref(250)]);
    assert_eq!(
        (report.new_issues, report.updated, report.unchanged),
        (1, 1, 249)
    );
    assert_eq!(report.bodies_indexed, 249);
    assert_eq!(report.watermark, Some(at(10, 0)), "watermark unchanged");

    let bodies = indexed_bodies(&h);
    assert_eq!(bodies.len(), 250);
    for (n, (indexed, excerpt)) in &bodies {
        assert!(indexed, "#{n}");
        assert_eq!(excerpt.as_deref(), Some(format!("Body of {n}").as_str()));
    }
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_incremental_state_kept(&state);
    assert!(state.last_full_at.unwrap() >= before - TimeDelta::seconds(1));
    assert_eq!(state.full_cursor, None);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        (&json["full"], &json["bodies_indexed"]),
        (&json!(true), &json!(249))
    );
}

#[test]
fn an_issue_closed_during_a_full_pass_is_picked_up_by_the_next_incremental_sync() {
    let h = harness(10);
    seed_without_bodies(&h, 1..=2);
    // #2 was closed at 10:20: a `state=open` listing never shows it.
    h.fixture.expect_get(FIRST, listing(1..=1, false));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    assert_eq!(stored_state(&h, 2), "open");

    // The next incremental pass still lists from the old watermark (10:00
    // minus the 10-minute overlap) and sees the closure.
    h.fixture.expect_get(
        format!("{ALL_SINCE}2026-11-20T09:50:00Z"),
        page(vec![issue(2, at(10, 20), "closed", 1)], None),
    );
    let report = h.indexer.sync(&repo(), Freshness::Default).unwrap();
    h.fixture.assert_drained();
    assert!(!report.full && !report.partial);
    assert_eq!(report.since, Some(at(9, 50)));
    assert_eq!(stored_state(&h, 2), "closed");
}

#[test]
fn a_full_pass_cut_short_is_partial_and_resumes_from_its_cursor() {
    let store = Store::memory().unwrap().shared();
    let h = harness_on(store.clone(), 1, Config::default());
    seed_without_bodies(&h, 1..=150);
    h.fixture.expect_get(FIRST, listing(1..=100, true));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.full && report.partial && report.limit_reached);
    assert_eq!((report.requests, report.bodies_indexed), (1, 100));
    assert!(
        report.warnings.len() == 1
            && report.warnings[0].contains("budget")
            && report.warnings[0].contains("sync --full o/r"),
        "{:?}",
        report.warnings
    );
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.full_cursor, Some(tick(100)));
    assert_incremental_state_kept(&state);
    assert_eq!(state.last_full_at, Some(at(0, 0)), "not complete");

    // An incremental pass in between keeps the cursor and does not resume it.
    let h = harness_on(store.clone(), 10, Config::default());
    h.fixture.expect_get(
        format!("{ALL_SINCE}2026-11-20T09:50:00Z"),
        page(vec![], None),
    );
    let report = h.indexer.sync(&repo(), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.full_cursor, Some(tick(100)));
    let watermark = state.since;

    // The next full pass resumes from the cursor.
    let h = harness_on(store.clone(), 10, Config::default());
    h.fixture
        .expect_get(full_from(100), listing(100..=150, false));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.full && !report.partial);
    assert_eq!(report.since, Some(tick(100)));
    assert_eq!((report.requests, report.bodies_indexed), (1, 50));
    assert!(report.new_refs.is_empty());
    assert!(indexed_bodies(&h).values().all(|(indexed, _)| *indexed));
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.full_cursor, None);
    assert_eq!(state.since, watermark, "watermark unchanged");
    assert!(state.last_full_at > Some(at(0, 0)));
}

#[test]
fn a_full_pass_cut_short_in_a_cluster_keeps_the_progress_before_it() {
    let h = harness(3);
    seed_without_bodies(&h, 1..=150);
    {
        let mut store = h.store.lock().unwrap();
        let mut state = store.sync_state(&repo()).unwrap();
        state.full_cursor = Some(tick(1));
        store.save_sync_state(&repo(), &state).unwrap();
    }
    h.fixture.expect_get(full_from(1), listing(1..=100, true));
    // Only items at 01:01:40 itself: no keyset progress, so `Link` is
    // followed, and the budget runs out on its second page.
    let cluster = vec![
        issue(100, tick(100), "open", 0),
        issue(101, tick(100), "open", 0),
    ];
    h.fixture
        .expect_get(full_from(100), page(cluster, Some(NEXT)));
    let next2 = "https://api.github.com/repositories/1/issues?state=open&page=3";
    h.fixture.expect_get(
        NEXT,
        page(vec![issue(102, tick(100), "open", 0)], Some(next2)),
    );
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.partial && report.limit_reached);
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    // Everything before the cluster is stored: resume there, not at 01:00:01.
    assert_eq!(state.full_cursor, Some(tick(100)));
    assert_incremental_state_kept(&state);
}

#[test]
fn a_full_pass_indexes_a_blank_body_without_an_excerpt() {
    let h = harness(10);
    seed_without_bodies(&h, 1..=2);
    let mut blank = open_issue(1);
    blank["body"] = json!(" \r\n ");
    let mut null_body = open_issue(2);
    null_body["body"] = Value::Null;
    h.fixture
        .expect_get(FIRST, page(vec![blank, null_body], None));
    let report = h.indexer.sync_full(&repo()).unwrap();
    assert_eq!(report.bodies_indexed, 2);
    for (n, (indexed, excerpt)) in indexed_bodies(&h) {
        assert!(indexed, "#{n}");
        assert_eq!(excerpt, None, "#{n}");
    }
}

#[test]
fn full_on_a_never_synced_repository_is_its_first_pass() {
    let h = harness(10);
    h.fixture.expect_get(FIRST, listing(1..=2, false));
    let before = Utc::now();
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.full && report.first_pass && !report.partial);
    assert_eq!(report.new_refs, [issue_ref(1), issue_ref(2)]);
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    // A first pass sets the watermark, as a plain first sync does.
    let since = state.since.unwrap();
    assert!(since >= before - TimeDelta::seconds(1));
    assert!(state.last_full_at.is_some() && state.full_cursor.is_none());

    // A second full pass re-lists the same issues: none is new, `since` stays.
    h.fixture.expect_get(FIRST, listing(1..=3, false));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.full && !report.first_pass);
    assert_eq!(report.new_refs, [issue_ref(3)]);
    assert_eq!(report.bodies_indexed, 0);
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.since, Some(since));
}

/// A full pass of `o/r` that waits for the sync lock while another process
/// completes a full listing (new `last_full_at`) and leaves `full_cursor`
/// as `cursor` (a later full pass of its own cut short), then lets go.
fn full_pass_after_another(
    cursor: Option<DateTime<Utc>>,
    script: &[(String, ApiResponse)],
) -> (Harness, contrib_scout_core::index::SyncReport) {
    let db = temp_db("sync-full-lock");
    let store = Store::open(&db).unwrap().shared();
    let h = harness_on(
        store.clone(),
        10,
        Config {
            lock_wait: "5s".into(),
            ..Config::default()
        },
    );
    seed_incremental(&h);
    for (path, response) in script {
        h.fixture.expect_get(path.as_str(), response.clone());
    }
    let mut other = Store::open(&db).unwrap();
    let held = other
        .lock_scope("sync o/r", std::time::Duration::ZERO)
        .unwrap();
    assert!(held.is_some());

    let report = std::thread::scope(|scope| {
        let syncing = scope.spawn(|| h.indexer.sync_full(&repo()).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(150));
        let mut state = other.sync_state(&repo()).unwrap();
        state.last_full_at = Some(at(11, 0));
        state.full_cursor = cursor;
        other.save_sync_state(&repo(), &state).unwrap();
        drop(held);
        syncing.join().unwrap()
    });
    (h, report)
}

#[test]
fn a_full_pass_is_skipped_when_another_completed_one_while_it_waited() {
    let (h, report) = full_pass_after_another(None, &[]);
    assert_eq!(report.skipped, Some(SyncSkip::Fresh));
    assert!(report.full);
    assert!(
        report.warnings[0].contains("completed a full listing"),
        "{:?}",
        report.warnings
    );
    assert_eq!(h.fixture.request_count(), 0);
}

#[test]
fn a_full_pass_still_runs_after_the_wait_when_a_cursor_is_pending() {
    // Another full listing completed, but a later one was cut short: its
    // cursor is pending, so this pass resumes it rather than skipping.
    let script = [(full_from(100), listing(100..=101, false))];
    let (h, report) = full_pass_after_another(Some(tick(100)), &script);
    h.fixture.assert_drained();
    assert_eq!(report.skipped, None, "{:?}", report.warnings);
    assert!(report.full && !report.partial);
    assert_eq!(report.since, Some(tick(100)));
    let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.full_cursor, None);
}

#[test]
fn a_full_pass_past_a_cluster_advances_its_cursor_and_completes() {
    let store = Store::memory().unwrap().shared();
    let h = harness_on(store.clone(), 4, Config::default());
    seed_without_bodies(&h, 1..=260);
    // Run 1 (4 requests): page 1, the cluster at 01:01:40 by `Link` (#261 is
    // new), past it by keyset, then one more keyset page; the 5th request is
    // refused.
    h.fixture.expect_get(FIRST, listing(1..=100, true));
    let cluster = vec![
        issue(100, tick(100), "open", 0),
        issue(261, tick(100), "open", 0),
    ];
    h.fixture
        .expect_get(full_from(100), page(cluster, Some(NEXT)));
    h.fixture.expect_get(NEXT, listing(101..=150, true));
    h.fixture
        .expect_get(full_from(150), listing(150..=200, true));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(report.partial && report.limit_reached);
    assert_eq!(
        report.warnings.len(),
        1,
        "one warning: {:?}",
        report.warnings
    );
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    // Past the cluster: resume from how far the pass got, not the cluster.
    assert_eq!(state.full_cursor, Some(tick(200)));

    // Run 2 resumes there and completes.
    let h = harness_on(store.clone(), 4, Config::default());
    h.fixture
        .expect_get(full_from(200), listing(200..=260, false));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.full_cursor, None);
    assert!(state.last_full_at > Some(at(0, 0)));
    assert_incremental_state_kept(&state);
    assert!(indexed_bodies(&h).values().all(|(indexed, _)| *indexed));
}

#[test]
fn a_full_pass_that_dies_mid_pass_resumes_from_its_last_page_checkpoint() {
    let store = Store::memory().unwrap().shared();
    let h = harness_on(store.clone(), 10, Config::default());
    seed_without_bodies(&h, 1..=150);
    h.fixture.expect_get(FIRST, listing(1..=100, true));
    // A failure that is not resumable ends the run before its final state
    // is written, as a crash or kill would: only the page checkpoint counts.
    h.fixture
        .expect_get(full_from(100), ApiResponse::new(200, "not json"));
    assert!(h.indexer.sync_full(&repo()).is_err());
    h.fixture.assert_drained();
    let state = store.lock().unwrap().sync_state(&repo()).unwrap();
    assert_eq!(state.full_cursor, Some(tick(100)));
    assert_incremental_state_kept(&state);

    let h = harness_on(store.clone(), 10, Config::default());
    h.fixture
        .expect_get(full_from(100), listing(100..=150, false));
    let report = h.indexer.sync_full(&repo()).unwrap();
    h.fixture.assert_drained();
    assert!(!report.partial);
    assert_eq!(report.since, Some(tick(100)));
}

#[test]
fn a_partial_incremental_pass_keeps_a_pending_full_cursor() {
    // Cut short by the budget (final state), or dying after its first page
    // (only the page checkpoint is written).
    for dies in [false, true] {
        let h = harness(if dies { 10 } else { 1 });
        seed_incremental(&h);
        {
            let mut store = h.store.lock().unwrap();
            let mut state = store.sync_state(&repo()).unwrap();
            state.full_cursor = Some(tick(100));
            store.save_sync_state(&repo(), &state).unwrap();
        }
        let more = "https://api.github.com/repositories/1/issues?state=all&page=2";
        h.fixture.expect_get(
            format!("{ALL_SINCE}2026-11-20T09:50:00Z"),
            page(vec![issue(1, at(10, 5), "open", 0)], Some(more)),
        );
        if dies {
            h.fixture.expect_get(
                format!("{ALL_SINCE}2026-11-20T10:05:00Z"),
                ApiResponse::new(200, "not json"),
            );
            assert!(h.indexer.sync(&repo(), Freshness::Fresh).is_err());
        } else {
            let report = h.indexer.sync(&repo(), Freshness::Fresh).unwrap();
            assert!(report.partial && !report.full);
        }
        h.fixture.assert_drained();
        let state = h.store.lock().unwrap().sync_state(&repo()).unwrap();
        assert!(state.partial, "dies: {dies}");
        assert_eq!(state.full_cursor, Some(tick(100)), "dies: {dies}");
    }
}

// ---------------------------------------------------------------------------
// Details
// ---------------------------------------------------------------------------

const ISSUE: &str = "/repos/o/r/issues/9";
const TIMELINE: &str = "/repos/o/r/issues/9/timeline?per_page=100";
const TIMELINE_TWO: &str = "https://api.github.com/repositories/1/issues/9/timeline?page=2";

fn comment(id: u32) -> Value {
    json!({
        "user": {"login": format!("user{id}")},
        "author_association": "NONE",
        "body": format!("comment {id}"),
        "created_at": "2026-11-02T00:00:00Z",
        "html_url": format!("https://github.com/o/r/issues/9#issuecomment-{id}"),
    })
}

fn cross_reference(number: u64, merged: bool) -> Value {
    json!({
        "event": "cross-referenced",
        "source": {"issue": {
            "number": number,
            "state": "open",
            "user": {"login": "someone"},
            "html_url": format!("https://github.com/o/r/pull/{number}"),
            "pull_request": {
                "html_url": format!("https://github.com/o/r/pull/{number}"),
                "merged_at": if merged { json!("2026-11-03T00:00:00Z") } else { Value::Null },
            },
        }},
    })
}

fn disconnected(number: u64) -> Value {
    json!({
        "event": "disconnected",
        "subject": {
            "html_url": format!("https://github.com/o/r/pull/{number}"),
            "pull_request": {"html_url": format!("https://github.com/o/r/pull/{number}")},
        },
    })
}

fn config_with_comments(n: u32) -> Config {
    Config {
        gate_comments: n,
        ..Config::default()
    }
}

/// Issue (3 comments, keep the last 2 → pages 1 and 2 of size 2) and a two-page timeline.
fn script_detail(fixture: &FixtureTransport, etags: bool) {
    let tag = |response: ApiResponse, etag: &str| {
        if etags {
            response.with_etag(etag)
        } else {
            response
        }
    };
    fixture.expect_get(
        ISSUE,
        tag(
            ApiResponse::json(200, &issue(9, at(5, 0), "open", 3)),
            "\"i\"",
        ),
    );
    fixture.expect_get(
        "/repos/o/r/issues/9/comments?per_page=2&page=1",
        tag(page(vec![comment(1), comment(2)], None), "\"c1\""),
    );
    fixture.expect_get(
        "/repos/o/r/issues/9/comments?per_page=2&page=2",
        tag(page(vec![comment(3)], None), "\"c2\""),
    );
    fixture.expect_get(
        TIMELINE,
        tag(
            page(
                vec![
                    json!({"event": "labeled"}),
                    cross_reference(10, false),
                    cross_reference(11, true),
                ],
                Some(TIMELINE_TWO),
            ),
            "\"t1\"",
        ),
    );
    fixture.expect_get(
        TIMELINE_TWO,
        tag(page(vec![disconnected(10)], None), "\"t2\""),
    );
}

#[test]
fn detail_reads_comments_and_timeline_prs_across_pages() {
    let h = harness_on(
        Store::memory().unwrap().shared(),
        10,
        config_with_comments(2),
    );
    script_detail(&h.fixture, false);
    let fetched = h
        .indexer
        .fetch_issue(&issue_ref(9), Freshness::Default)
        .unwrap();
    h.fixture.assert_drained();
    let detail = fetched.detail;
    assert_eq!(detail.body.as_deref(), Some("Body of 9"));
    assert_eq!(detail.author.as_deref(), Some("reporter"));
    let bodies: Vec<_> = detail.comments.iter().map(|c| c.body.as_str()).collect();
    assert_eq!(bodies, ["comment 2", "comment 3"]);
    // PR 10 cross-referenced the issue; a later `disconnected` does not undo that.
    assert_eq!(detail.linked_prs.len(), 2, "{:?}", detail.linked_prs);
    let pr = &detail.linked_prs[0];
    assert_eq!(pr.url, "https://github.com/o/r/pull/10");
    assert_eq!(pr.event, "cross-referenced");
    assert_eq!(pr.state.as_deref(), Some("open"));
    assert_eq!(pr.author.as_deref(), Some("someone"));
    let pr = &detail.linked_prs[1];
    assert_eq!(pr.url, "https://github.com/o/r/pull/11");
    assert_eq!(pr.event, "cross-referenced");
    assert_eq!(pr.state.as_deref(), Some("merged"));
    assert_eq!(pr.author.as_deref(), Some("someone"));
    assert!(fetched.warnings.is_empty());

    // The detail read refreshed the index row.
    let row = h.store.lock().unwrap().issue(&issue_ref(9)).unwrap();
    assert_eq!(row.unwrap().data.comments, 3);

    // Within issue_detail_ttl: zero requests.
    h.indexer.issue(&issue_ref(9), Freshness::Default).unwrap();
    assert_eq!(h.fixture.request_count(), 5);
}

#[test]
fn cross_origin_timeline_link_is_refused() {
    let h = harness_on(
        Store::memory().unwrap().shared(),
        10,
        config_with_comments(0),
    );
    h.fixture.expect_get(
        ISSUE,
        ApiResponse::json(200, &issue(9, at(5, 0), "open", 0)),
    );
    h.fixture.expect_get(
        TIMELINE,
        page(
            vec![cross_reference(10, false)],
            Some("https://example.com/repos/o/r/issues/9/timeline?page=2"),
        ),
    );
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Default)
        .unwrap_err();
    assert!(format!("{error:#}").contains("refusing"), "{error:#}");
    assert_eq!(h.fixture.request_count(), 2);
    assert!(!paths(&h.fixture).iter().any(|p| p.contains("example.com")));
}

#[test]
fn missing_issue_is_not_found() {
    let h = harness_on(
        Store::memory().unwrap().shared(),
        10,
        config_with_comments(0),
    );
    h.fixture.expect_get(
        ISSUE,
        ApiResponse::json(404, &json!({"message": "Not Found"})),
    );
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Default)
        .unwrap_err();
    assert!(matches!(
        ScoutError::find(&error),
        Some(ScoutError::NotFound { .. })
    ));
}

#[test]
fn issue_live_revalidates_and_never_falls_back_to_cache() {
    let h = harness_on(
        Store::memory().unwrap().shared(),
        20,
        config_with_comments(2),
    );
    script_detail(&h.fixture, true);
    h.indexer
        .fetch_issue(&issue_ref(9), Freshness::Default)
        .unwrap();

    // Everything unchanged: five 304s still count as live confirmation.
    for _ in 0..5 {
        h.fixture.expect_any_get(ApiResponse::not_modified());
    }
    let live = Freshness::Live.live().unwrap();
    let detail = h.indexer.issue_live(&issue_ref(9), live).unwrap();
    assert!(detail.not_modified());
    assert_eq!(detail.get().linked_prs.len(), 2);
    let revalidation = h.fixture.requests()[5..].to_vec();
    assert!(revalidation.iter().all(|r| match r {
        Recorded::Get(request) => request.if_none_match.is_some(),
        Recorded::Graphql { .. } => false,
    }));

    // Network down: an error, not the cached copy.
    h.fixture.expect_network_down(ISSUE);
    let error = h.indexer.issue_live(&issue_ref(9), live).unwrap_err();
    assert!(matches!(
        ScoutError::find(&error),
        Some(ScoutError::NetworkUnavailable { .. })
    ));
    // The cached read still works offline.
    assert!(h.indexer.issue(&issue_ref(9), Freshness::Offline).is_ok());
}

/// A `connected` / `disconnected` event as GitHub really sends it (recorded
/// from cli/cli#15019, trimmed): a bare `subject`, no `pull_request` key.
fn sidebar_event(event: &str, number: u64, state: &str, merged: bool) -> Value {
    json!({
        "event": event,
        "actor": {"login": "Copilot", "type": "Bot"},
        "created_at": "2026-11-16T14:11:14Z",
        "subject": {
            "draft": false,
            "merged_at": if merged { json!("2026-11-18T17:25:29Z") } else { Value::Null },
            "number": number,
            "repository": {"full_name": "cli/cli", "html_url": "https://github.com/cli/cli"},
            "state": state,
            "title": "Fix workflow log truncation after long lines",
            "type": "pull_request",
            "url": format!("https://api.github.com/repos/cli/cli/pulls/{number}"),
        },
    })
}

#[test]
fn real_shape_sidebar_events_link_and_unlink_prs() {
    use contrib_scout_core::index::apply_pr_event;
    let mut prs = std::collections::BTreeMap::new();
    apply_pr_event(&sidebar_event("connected", 15065, "merged", true), &mut prs);
    apply_pr_event(&sidebar_event("connected", 15070, "open", false), &mut prs);
    let merged = &prs["https://github.com/cli/cli/pull/15065"];
    assert_eq!(merged.event, "connected");
    assert_eq!(merged.state.as_deref(), Some("merged"));
    assert_eq!(merged.author, None);
    assert_eq!(
        prs["https://github.com/cli/cli/pull/15070"]
            .state
            .as_deref(),
        Some("open")
    );
    apply_pr_event(
        &sidebar_event("disconnected", 15070, "open", false),
        &mut prs,
    );
    assert_eq!(prs.len(), 1);
}

/// A `cross-referenced` event for `cli/cli#number`, opened by `someone`.
fn cli_cross_reference(number: u64) -> Value {
    json!({
        "event": "cross-referenced",
        "source": {"issue": {
            "number": number,
            "state": "open",
            "user": {"login": "someone"},
            "html_url": format!("https://github.com/cli/cli/pull/{number}"),
            "pull_request": {
                "html_url": format!("https://github.com/cli/cli/pull/{number}"),
                "merged_at": Value::Null,
            },
        }},
    })
}

#[test]
fn disconnect_only_undoes_a_sidebar_link_not_a_cross_reference() {
    use contrib_scout_core::index::apply_pr_event;
    const URL: &str = "https://github.com/cli/cli/pull/15070";
    let cross = cli_cross_reference(15070);
    let connected = sidebar_event("connected", 15070, "open", false);
    let disconnected = sidebar_event("disconnected", 15070, "open", false);
    let fold = |events: &[&Value]| {
        let mut prs = std::collections::BTreeMap::new();
        for event in events {
            apply_pr_event(event, &mut prs);
        }
        prs
    };

    // A cross-reference cannot be undone, whichever order the events come in.
    for events in [
        [&cross, &connected, &disconnected],
        [&connected, &cross, &disconnected],
        [&cross, &disconnected, &connected],
    ] {
        let prs = fold(&events);
        assert_eq!(prs.len(), 1, "{prs:?}");
        let pr = &prs[URL];
        assert_eq!(pr.event, "cross-referenced");
        assert_eq!(pr.author.as_deref(), Some("someone"), "{events:?}");
        assert_eq!(pr.state.as_deref(), Some("open"));
    }

    // A sidebar-only link is undone, and a later `connected` links it again.
    assert!(fold(&[&connected, &disconnected]).is_empty());
    let prs = fold(&[&connected, &disconnected, &connected]);
    assert_eq!(prs[URL].event, "connected");
    assert_eq!(prs[URL].state.as_deref(), Some("open"));
}

#[test]
fn issue_detail_says_when_the_number_is_a_pull_request() {
    let h = harness(10);
    let mut body = issue(9, at(1, 0), "open", 0);
    body["pull_request"] = json!({"html_url": "https://github.com/o/r/pull/9"});
    h.fixture.expect_get(ISSUE, ApiResponse::json(200, &body));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    let detail = h.indexer.issue(&issue_ref(9), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();
    assert!(detail.is_pull_request);
    assert!(h
        .store
        .lock()
        .unwrap()
        .issue(&issue_ref(9))
        .unwrap()
        .is_none());
}

// ---------------------------------------------------------------------------
// Issues that left the repository (transferred, deleted, converted)
// ---------------------------------------------------------------------------

/// Indexes open issues 8 and 9 as fetched an hour ago and puts a shortlist
/// mark on 9.
fn seed_indexed(h: &Harness) {
    let fetched = Utc::now() - TimeDelta::hours(1);
    let rows: Vec<_> = [8, 9]
        .into_iter()
        .map(|n| {
            let raw = issue(n, at(1, 0), "open", 0);
            (parse_issue_row(&repo(), &raw, fetched).unwrap(), raw)
        })
        .collect();
    let mut store = h.store.lock().unwrap();
    store.save_issues(&rows).unwrap();
    mark_issue(
        &mut store,
        NewIssueMark {
            issue: issue_ref(9),
            verdict: IssueVerdict::Shortlist,
            reason: None,
            note: "worth doing".into(),
            expires_at: None,
        },
        &"agent-a".parse().unwrap(),
        Utc::now(),
    )
    .unwrap();
}

/// What `candidates` and `discover` read from the index.
fn candidate_numbers(h: &Harness) -> Vec<u64> {
    let mut numbers: Vec<u64> = h
        .store
        .lock()
        .unwrap()
        .open_unassigned_issues(&[])
        .unwrap()
        .iter()
        .map(|indexed| indexed.row.issue.number)
        .collect();
    numbers.sort_unstable();
    numbers
}

fn stored_state(h: &Harness, number: u64) -> String {
    let store = h.store.lock().unwrap();
    let row = store.issue(&issue_ref(number)).unwrap().unwrap().data;
    row.state.as_str().to_owned()
}

/// The issue mark and its history survive a tombstone.
fn assert_mark_kept(h: &Harness) {
    let store = h.store.lock().unwrap();
    let status = store.issue_mark_status(&issue_ref(9), Utc::now()).unwrap();
    assert_eq!(status.unwrap().mark.note, "worth doing");
    assert_eq!(store.issue_mark_history(&issue_ref(9)).unwrap().len(), 1);
}

fn assert_gone_error(error: &anyhow::Error, reason: &str) {
    assert!(
        matches!(ScoutError::find(error), Some(ScoutError::NotFound { .. })),
        "{error:#}"
    );
    let message = format!("{error:#}");
    assert!(
        message.contains("issue o/r#9 no longer exists in o/r"),
        "{message}"
    );
    assert!(message.contains(reason), "{message}");
    assert!(
        message.contains("it is no longer offered as a candidate"),
        "{message}"
    );
}

#[test]
fn detail_404_takes_the_issue_out_of_candidates_and_keeps_its_mark() {
    let h = harness(10);
    seed_indexed(&h);
    assert_eq!(candidate_numbers(&h), [8, 9]);
    h.fixture.expect_get(
        ISSUE,
        ApiResponse::json(404, &json!({"message": "Not Found"})),
    );
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Default)
        .unwrap_err();
    assert_gone_error(&error, "HTTP 404");
    assert_eq!(candidate_numbers(&h), [8]);
    assert_eq!(stored_state(&h, 9), GONE_STATE);
    assert_mark_kept(&h);

    // The cached 404 answers again without touching anything else.
    let again = h
        .indexer
        .issue(&issue_ref(9), Freshness::Default)
        .unwrap_err();
    assert!(
        format!("{again:#}").contains("no longer exists"),
        "{again:#}"
    );
    assert_eq!(h.fixture.request_count(), 1);
}

#[test]
fn live_410_and_301_take_the_issue_out_of_candidates() {
    for (status, reason) in [(410, "HTTP 410"), (301, "HTTP 301: transferred")] {
        let h = harness(10);
        seed_indexed(&h);
        h.fixture.expect_get(
            ISSUE,
            ApiResponse::json(status, &json!({"message": "gone or moved"})),
        );
        let live = Freshness::Live.live().unwrap();
        let error = h.indexer.issue_live(&issue_ref(9), live).unwrap_err();
        assert_gone_error(&error, reason);
        assert_eq!(candidate_numbers(&h), [8], "HTTP {status}");
        assert_mark_kept(&h);
    }
}

#[test]
fn followed_transfer_redirect_takes_the_issue_out_of_candidates() {
    let h = harness(10);
    seed_indexed(&h);
    // `gh` followed the 301: the answer is the issue in its new repository.
    let mut moved = issue(12, at(2, 0), "open", 0);
    moved["repository_url"] = json!("https://api.github.com/repos/new/home");
    moved["html_url"] = json!("https://github.com/new/home/issues/12");
    h.fixture.expect_get(ISSUE, ApiResponse::json(200, &moved));
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Fresh)
        .unwrap_err();
    assert_gone_error(&error, "now new/home#12");
    h.fixture.assert_drained();
    assert_eq!(candidate_numbers(&h), [8]);
    // The new issue is not stored under the old repository.
    let store = h.store.lock().unwrap();
    assert!(store.issue(&issue_ref(12)).unwrap().is_none());
    drop(store);
    assert_mark_kept(&h);

    // The same number under another name is a renamed repository, whose
    // listing `gh` follows too: the issue stays a candidate.
    let h = harness(10);
    seed_indexed(&h);
    let mut renamed = issue(9, at(2, 0), "open", 0);
    renamed["repository_url"] = json!("https://api.github.com/repos/o/renamed");
    renamed["html_url"] = json!("https://github.com/o/renamed/issues/9");
    h.fixture
        .expect_get(ISSUE, ApiResponse::json(200, &renamed));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    h.indexer.issue(&issue_ref(9), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();
    assert_eq!(candidate_numbers(&h), [8, 9]);
}

#[test]
fn a_cached_404_tombstones_only_rows_fetched_before_it() {
    let cached_404 = |h: &Harness, at: DateTime<Utc>| {
        h.store
            .lock()
            .unwrap()
            .save_response(
                &CachedResponse {
                    key: format!("GET {ISSUE}"),
                    status: 404,
                    etag: None,
                    last_modified: None,
                    headers: Vec::new(),
                    body: br#"{"message":"Not Found"}"#.to_vec(),
                },
                at,
            )
            .unwrap();
    };
    // A 404 cached after the row was indexed (e.g. before this rule existed).
    let h = harness(10);
    seed_indexed(&h);
    cached_404(&h, Utc::now());
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Offline)
        .unwrap_err();
    assert_gone_error(&error, "HTTP 404");
    assert_eq!(candidate_numbers(&h), [8]);
    assert_eq!(h.fixture.request_count(), 0);

    // A 404 cached before the row was indexed says nothing about it.
    let h = harness(10);
    seed_indexed(&h);
    cached_404(&h, Utc::now() - TimeDelta::hours(2));
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Offline)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("was not found in o/r"),
        "{error:#}"
    );
    assert_eq!(candidate_numbers(&h), [8, 9]);
}

#[test]
fn transient_failures_never_remove_an_issue() {
    let h = harness(10);
    seed_indexed(&h);
    h.fixture.expect_get(
        ISSUE,
        ApiResponse::json(500, &json!({"message": "Server Error"})),
    );
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Fresh)
        .unwrap_err();
    assert!(matches!(
        ScoutError::find(&error),
        Some(ScoutError::HttpStatus { status: 500, .. })
    ));
    h.fixture.expect_network_down(ISSUE);
    let live = Freshness::Live.live().unwrap();
    let error = h.indexer.issue_live(&issue_ref(9), live).unwrap_err();
    assert!(matches!(
        ScoutError::find(&error),
        Some(ScoutError::NetworkUnavailable { .. })
    ));
    h.fixture.expect_get(
        ISSUE,
        ApiResponse::json(429, &json!({"message": "rate limited"})),
    );
    assert!(h.indexer.issue(&issue_ref(9), Freshness::Fresh).is_err());
    h.fixture.assert_drained();
    assert_eq!(candidate_numbers(&h), [8, 9]);
    assert_eq!(stored_state(&h, 9), "open");
}

#[test]
fn a_pull_request_detail_takes_the_number_out_of_candidates() {
    let h = harness(10);
    seed_indexed(&h);
    let mut body = issue(9, at(2, 0), "open", 0);
    body["pull_request"] = json!({"html_url": "https://github.com/o/r/pull/9"});
    h.fixture.expect_get(ISSUE, ApiResponse::json(200, &body));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    let detail = h.indexer.issue(&issue_ref(9), Freshness::Fresh).unwrap();
    assert!(detail.is_pull_request);
    assert_eq!(candidate_numbers(&h), [8]);
    assert_mark_kept(&h);
}

#[test]
fn only_live_reads_need_the_issue_to_name_its_repository() {
    let h = harness(10);
    let mut bare = issue(9, at(2, 0), "open", 0);
    bare.as_object_mut().unwrap().remove("html_url");

    // `issue show` and the index are unchanged.
    h.fixture.expect_get(ISSUE, ApiResponse::json(200, &bare));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    h.indexer.issue(&issue_ref(9), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();

    // A gate read cannot tell which repository answered: fail closed.
    h.fixture.expect_get(ISSUE, ApiResponse::json(200, &bare));
    let live = Freshness::Live.live().unwrap();
    let error = h.indexer.issue_live(&issue_ref(9), live).unwrap_err();
    assert!(
        format!("{error:#}").contains("names no repository"),
        "{error:#}"
    );
    h.fixture.assert_drained();
}

#[test]
fn a_tombstone_survives_stale_pages_and_yields_to_a_later_listing() {
    let h = harness(10);
    seed_indexed(&h);
    let gone_at = Utc::now() - TimeDelta::minutes(10);
    assert!(h
        .store
        .lock()
        .unwrap()
        .mark_issue_gone(&issue_ref(9), gone_at)
        .unwrap());
    assert_eq!(candidate_numbers(&h), [8]);

    // A page fetched before the "gone" answer (a sync racing the detail
    // read) does not bring it back, even with a newer `updated_at`.
    let raw = issue(9, at(3, 0), "open", 1);
    let stale = parse_issue_row(&repo(), &raw, gone_at - TimeDelta::minutes(1)).unwrap();
    let stats = h
        .store
        .lock()
        .unwrap()
        .save_issues(&[(stale, raw)])
        .unwrap();
    assert_eq!(stats.unchanged, 1);
    assert_eq!(candidate_numbers(&h), [8]);
    assert_eq!(stored_state(&h, 9), GONE_STATE);

    // A sync that does not list it leaves the tombstone alone...
    h.fixture
        .expect_get(FIRST, page(vec![issue(8, at(1, 0), "open", 0)], None));
    h.indexer.sync(&repo(), Freshness::Fresh).unwrap();
    assert_eq!(candidate_numbers(&h), [8]);

    // ...and one that lists it again (GitHub says it is back) re-adds it.
    h.fixture.expect_any_get(page(
        vec![issue(8, at(1, 0), "open", 0), issue(9, at(1, 0), "open", 0)],
        None,
    ));
    let report = h.indexer.sync(&repo(), Freshness::Fresh).unwrap();
    h.fixture.assert_drained();
    assert!(report.has_changes());
    assert_eq!(candidate_numbers(&h), [8, 9]);
    assert_mark_kept(&h);
}

#[test]
fn a_404_for_an_unindexed_issue_does_not_claim_it_was_removed() {
    let h = harness(10);
    h.fixture.expect_get(
        ISSUE,
        ApiResponse::json(404, &json!({"message": "Not Found"})),
    );
    let error = h
        .indexer
        .issue(&issue_ref(9), Freshness::Fresh)
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("was not found in o/r (HTTP 404"),
        "{message}"
    );
    assert!(!message.contains("no longer"), "{message}");
}

#[test]
fn indexed_labels_cover_one_repository_or_every_repository_of_an_owner() {
    let mut store = Store::memory().unwrap();
    let row = |issue: &str, labels: &[&str]| {
        let now = at(10, 0);
        (
            contrib_scout_core::models::IssueRow {
                issue: issue.parse().unwrap(),
                title: issue.into(),
                state: contrib_scout_core::models::IssueState::Open,
                labels: labels.iter().map(|l| (*l).to_owned()).collect(),
                assignees: Vec::new(),
                comments: 0,
                created_at: None,
                updated_at: now,
                fetched_at: now,
            },
            json!({}),
        )
    };
    store
        .save_issues(&[
            row("acme/widget#1", &["🌱 good first issue", "bug"]),
            row("acme/widget#2", &["bug"]),
            row("acme/other#3", &["Good First Issue"]),
            row("acmeco/tool#4", &["acmeco only"]),
        ])
        .unwrap();
    let labels = |owner: &str, repo: Option<&str>| {
        let repo: Option<RepoName> = repo.map(|r| r.parse().unwrap());
        let (count, labels) = store.indexed_labels(owner, repo.as_ref()).unwrap();
        (count, labels.into_iter().collect::<Vec<_>>())
    };
    assert_eq!(
        labels("acme", Some("Acme/Widget")),
        (2, vec!["bug".into(), "🌱 good first issue".into()])
    );
    assert_eq!(
        labels("ACME", None),
        (
            3,
            vec![
                "Good First Issue".into(),
                "bug".into(),
                "🌱 good first issue".into()
            ]
        )
    );
    assert_eq!(labels("nobody", None), (0, Vec::new()));
}
