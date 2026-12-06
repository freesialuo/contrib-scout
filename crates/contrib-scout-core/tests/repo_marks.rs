//! Repository marks: the model and the `repo_marks` table.

use chrono::{DateTime, TimeZone, Utc};
use contrib_scout_core::repo_marks::{RepoMark, RepoVerdict};
use contrib_scout_core::store::Store;
use contrib_scout_core::{AgentId, RepoName, ScoutError};
use serde_json::json;

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

fn agent() -> AgentId {
    "agent-a".parse().unwrap()
}

fn repo(text: &str) -> RepoName {
    text.parse().unwrap()
}

fn mark(name: &str, verdict: RepoVerdict, note: &str, day: u32) -> RepoMark {
    RepoMark::new(repo(name), verdict, note, &agent(), at(day)).unwrap()
}

#[test]
fn new_trims_the_note_and_checks_it_like_an_issue_mark() {
    let mark = mark("o/r", RepoVerdict::Skip, "  too big  ", 1);
    assert_eq!(mark.note, "too big");
    for note in ["", "   ", "two\nlines"] {
        let error =
            RepoMark::new(repo("o/r"), RepoVerdict::Good, note, &agent(), at(1)).expect_err(note);
        assert!(matches!(error, ScoutError::Usage(_)), "{note:?}: {error}");
    }
}

#[test]
fn verdicts_serialise_lowercase_and_parse_case_insensitively() {
    let mark = mark("o/r", RepoVerdict::Good, "nice", 1);
    let value = serde_json::to_value(&mark).unwrap();
    assert_eq!(
        value,
        json!({
            "repo": "o/r",
            "verdict": "good",
            "note": "nice",
            "marked_by": "agent-a",
            "marked_at": "2026-11-01T12:00:00Z",
        })
    );
    assert_eq!("SKIP".parse::<RepoVerdict>().unwrap(), RepoVerdict::Skip);
    assert!("maybe".parse::<RepoVerdict>().is_err());
}

#[test]
fn put_replaces_and_returns_the_previous_mark() {
    let mut store = Store::memory().unwrap();
    let first = mark("o/r", RepoVerdict::Skip, "too big", 1);
    assert_eq!(store.put_repo_mark(&first).unwrap(), None);
    assert_eq!(store.repo_mark(&repo("O/R")).unwrap(), Some(first.clone()));

    // Repository names compare case-insensitively: one row per repository.
    let second = mark("O/R", RepoVerdict::Good, "changed my mind", 2);
    assert_eq!(store.put_repo_mark(&second).unwrap(), Some(first));
    assert_eq!(store.repo_mark(&repo("o/r")).unwrap(), Some(second.clone()));
    assert_eq!(store.repo_marks(None).unwrap(), (vec![second], Vec::new()));
}

#[test]
fn delete_returns_the_removed_mark() {
    let mut store = Store::memory().unwrap();
    let mark = mark("o/r", RepoVerdict::Skip, "too big", 1);
    store.put_repo_mark(&mark).unwrap();
    assert_eq!(store.delete_repo_mark(&repo("O/r")).unwrap(), Some(mark));
    assert_eq!(store.repo_mark(&repo("o/r")).unwrap(), None);
    assert_eq!(store.delete_repo_mark(&repo("o/r")).unwrap(), None);
}

#[test]
fn list_is_newest_first_and_filters_by_verdict() {
    let mut store = Store::memory().unwrap();
    let old = mark("a/old", RepoVerdict::Skip, "old", 1);
    let good = mark("b/good", RepoVerdict::Good, "good", 2);
    let new = mark("c/new", RepoVerdict::Skip, "new", 3);
    for mark in [&old, &good, &new] {
        store.put_repo_mark(mark).unwrap();
    }
    let (all, skipped) = store.repo_marks(None).unwrap();
    assert!(skipped.is_empty());
    assert_eq!(all, [new.clone(), good.clone(), old.clone()]);
    let (skips, _) = store.repo_marks(Some(RepoVerdict::Skip)).unwrap();
    assert_eq!(skips, [new, old]);
    let (goods, _) = store.repo_marks(Some(RepoVerdict::Good)).unwrap();
    assert_eq!(goods, std::slice::from_ref(&good));

    let (by_key, _) = store.repo_marks_by_key().unwrap();
    assert_eq!(by_key.len(), 3);
    assert_eq!(by_key.get("b/good"), Some(&good));
}
