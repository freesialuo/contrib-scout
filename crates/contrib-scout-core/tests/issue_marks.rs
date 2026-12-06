//! Issue marks: storage, history, index snapshot, changed_since_mark, expiry (§5b).

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use contrib_scout_core::index::parse_issue_row;
use contrib_scout_core::issue_marks::{
    changed_since_mark, issue_reminders, mark_issue, IssueMark, IssueMarkAction, IssueMarkFilter,
    IssueVerdict, MarkGuard, NewIssueMark, SkipReason,
};
use contrib_scout_core::models::ReminderKind;
use contrib_scout_core::policy::human_line;
use contrib_scout_core::store::Store;
use contrib_scout_core::{AgentId, IssueRef, ScoutError};
use serde_json::json;

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

fn agent() -> AgentId {
    "agent-a".parse().unwrap()
}

fn issue(text: &str) -> IssueRef {
    text.parse().unwrap()
}

fn index(store: &mut Store, reference: &IssueRef, updated: DateTime<Utc>, comments: u32) {
    let raw = json!({
        "number": reference.number,
        "title": "t",
        "state": "open",
        "labels": [],
        "assignees": [],
        "comments": comments,
        "updated_at": updated.to_rfc3339(),
    });
    let row = parse_issue_row(&reference.repo, &raw, updated).unwrap();
    store.save_issues(&[(row, raw)]).unwrap();
}

fn skip(reference: &IssueRef) -> NewIssueMark {
    NewIssueMark {
        issue: reference.clone(),
        verdict: IssueVerdict::Skip,
        reason: Some(SkipReason::TooLarge),
        note: "Needs a redesign of the parser".into(),
        expires_at: None,
    }
}

#[test]
fn put_get_delete_with_history() {
    let mut store = Store::memory().unwrap();
    let reference = issue("o/r#7");
    assert_eq!(store.issue_mark(&reference).unwrap(), None);

    let mark = mark_issue(&mut store, skip(&reference), &agent(), at(1)).unwrap();
    assert_eq!(store.issue_mark(&reference).unwrap(), Some(mark.clone()));
    // Case-insensitive lookup, like GitHub names.
    assert!(store.issue_mark(&issue("O/R#7")).unwrap().is_some());

    let shortlist = NewIssueMark {
        verdict: IssueVerdict::Shortlist,
        reason: None,
        note: "Actually small".into(),
        ..skip(&reference)
    };
    let overwritten = mark_issue(&mut store, shortlist, &agent(), at(2)).unwrap();
    assert_eq!(overwritten.verdict, IssueVerdict::Shortlist);

    let removed = store
        .delete_issue_mark(&reference, &agent(), at(3))
        .unwrap();
    assert_eq!(removed, Some(overwritten.clone()));
    assert_eq!(store.issue_mark(&reference).unwrap(), None);
    assert_eq!(
        store
            .delete_issue_mark(&reference, &agent(), at(4))
            .unwrap(),
        None
    );

    let history = store.issue_mark_history(&reference).unwrap();
    let actions: Vec<_> = history.iter().map(|e| e.action).collect();
    assert_eq!(
        actions,
        [
            IssueMarkAction::Mark,
            IssueMarkAction::Mark,
            IssueMarkAction::Unmark
        ]
    );
    assert_eq!(history[0].mark.as_ref(), Some(&mark));
    assert_eq!(history[2].mark.as_ref(), Some(&overwritten));
    assert_eq!(history[2].at, at(3));
}

#[test]
fn unmark_of_a_never_marked_issue_writes_no_history() {
    let mut store = Store::memory().unwrap();
    let reference = issue("o/r#8");
    assert_eq!(
        store
            .delete_issue_mark(&reference, &agent(), at(1))
            .unwrap(),
        None
    );
    assert!(store.issue_mark_history(&reference).unwrap().is_empty());
}

#[test]
fn validation_requires_reason_for_skip_only_and_a_note() {
    let mut store = Store::memory().unwrap();
    let reference = issue("o/r#1");
    let cases = [
        NewIssueMark {
            reason: None,
            ..skip(&reference)
        },
        NewIssueMark {
            verdict: IssueVerdict::Shortlist,
            ..skip(&reference)
        },
        NewIssueMark {
            note: "  ".into(),
            ..skip(&reference)
        },
        NewIssueMark {
            expires_at: Some(at(1)),
            ..skip(&reference)
        },
    ];
    for case in cases {
        let error = mark_issue(&mut store, case, &agent(), at(2)).unwrap_err();
        assert!(
            matches!(ScoutError::find(&error), Some(ScoutError::Usage(_))),
            "{error:#}"
        );
    }
    assert!(store.issue_mark_history(&reference).unwrap().is_empty());
    assert_eq!(
        "needs-special-env".parse::<SkipReason>().unwrap(),
        SkipReason::NeedsSpecialEnv
    );
    assert!("lazy".parse::<SkipReason>().is_err());
    assert!("maybe".parse::<IssueVerdict>().is_err());
}

#[test]
fn snapshot_comes_from_the_index_and_detects_changes() {
    let mut store = Store::memory().unwrap();
    let reference = issue("o/r#7");
    index(&mut store, &reference, at(1), 2);

    let mark = mark_issue(&mut store, skip(&reference), &agent(), at(2)).unwrap();
    assert_eq!(mark.seen_updated_at, Some(at(1)));
    assert_eq!(mark.seen_comments, Some(2));
    let status = store.issue_mark_status(&reference, at(2)).unwrap().unwrap();
    assert_eq!(status.changed_since_mark, Some(false));

    // A sync brings a new comment.
    index(&mut store, &reference, at(3), 3);
    let status = store.issue_mark_status(&reference, at(3)).unwrap().unwrap();
    assert_eq!(status.changed_since_mark, Some(true));
    assert_eq!(status.current_comments, Some(3));

    // The reminder carries it and the human line shows it.
    let reminders = issue_reminders(&store, &reference, at(3)).unwrap();
    assert_eq!(reminders.len(), 2);
    assert_eq!(reminders[0].kind, ReminderKind::Unmarked);
    let issue_reminder = &reminders[1];
    assert_eq!(issue_reminder.kind, ReminderKind::IssueMarked);
    let details = issue_reminder.issue_mark.as_ref().unwrap();
    assert_eq!(details.changed_since_mark, Some(true));
    assert_eq!(details.verdict, IssueVerdict::Skip);
    let line = human_line(issue_reminder);
    assert!(line.contains("o/r#7: marked skip (too_large)"), "{line}");
    assert!(line.contains("[changed since mark]"), "{line}");
    let json = serde_json::to_value(issue_reminder).unwrap();
    assert_eq!(json["kind"], "issue_marked");
    assert_eq!(json["issue_mark"]["changed_since_mark"], true);
}

#[test]
fn unindexed_issue_has_no_snapshot() {
    let mut store = Store::memory().unwrap();
    let reference = issue("o/r#8");
    let mark = mark_issue(&mut store, skip(&reference), &agent(), at(2)).unwrap();
    assert_eq!((mark.seen_updated_at, mark.seen_comments), (None, None));
    assert_eq!(changed_since_mark(&mark, None), None);
    // Indexed later: changed only if updated after the mark.
    index(&mut store, &reference, at(1), 0);
    let status = store.issue_mark_status(&reference, at(3)).unwrap().unwrap();
    assert_eq!(status.changed_since_mark, Some(false));
    index(&mut store, &reference, at(4), 0);
    let status = store.issue_mark_status(&reference, at(5)).unwrap().unwrap();
    assert_eq!(status.changed_since_mark, Some(true));
}

#[test]
fn expiry_and_list_filters() {
    let mut store = Store::memory().unwrap();
    let expiring = NewIssueMark {
        expires_at: Some(at(10)),
        ..skip(&issue("o/r#1"))
    };
    mark_issue(&mut store, expiring, &agent(), at(1)).unwrap();
    mark_issue(&mut store, skip(&issue("o/other#2")), &agent(), at(2)).unwrap();
    let shortlist = NewIssueMark {
        verdict: IssueVerdict::Shortlist,
        reason: None,
        ..skip(&issue("o/r#3"))
    };
    mark_issue(&mut store, shortlist, &agent(), at(3)).unwrap();

    let all = store.issue_marks(&IssueMarkFilter::default()).unwrap();
    let refs: Vec<String> = all.iter().map(|m| m.issue.to_string()).collect();
    assert_eq!(refs, ["o/r#3", "o/other#2", "o/r#1"], "newest first");

    let skips = store
        .issue_marks(&IssueMarkFilter {
            verdict: Some(IssueVerdict::Skip),
            ..IssueMarkFilter::default()
        })
        .unwrap();
    assert_eq!(skips.len(), 2);
    let in_repo = store
        .issue_marks(&IssueMarkFilter {
            repo: Some("O/R".parse().unwrap()),
            ..IssueMarkFilter::default()
        })
        .unwrap();
    assert_eq!(in_repo.len(), 2);

    // Expired marks are kept, but are not active.
    let later = at(10) + TimeDelta::seconds(1);
    let active = store
        .issue_marks(&IssueMarkFilter {
            active_at: Some(later),
            ..IssueMarkFilter::default()
        })
        .unwrap();
    assert_eq!(active.len(), 2);
    let expired = store
        .issue_mark_status(&issue("o/r#1"), later)
        .unwrap()
        .unwrap();
    assert!(!expired.active);
    assert!(
        store
            .issue_mark_status(&issue("o/r#1"), at(9))
            .unwrap()
            .unwrap()
            .active
    );
    let reminder = &issue_reminders(&store, &issue("o/r#1"), later).unwrap()[1];
    assert!(human_line(reminder).contains("[expired]"));
}

#[test]
fn tracked_repositories() {
    let mut store = Store::memory().unwrap();
    let repo = "o/r".parse().unwrap();
    assert!(store.add_tracked(&repo, Some(&agent()), at(1)).unwrap());
    assert!(!store
        .add_tracked(&"O/R".parse().unwrap(), None, at(2))
        .unwrap());
    let tracked = store.tracked_repos().unwrap();
    assert_eq!(tracked.len(), 1);
    assert_eq!(tracked[0].added_by, Some(agent()));
    assert!(store.remove_tracked(&repo).unwrap());
    assert!(!store.remove_tracked(&repo).unwrap());
    assert!(store.tracked_repos().unwrap().is_empty());
}

// --- guarded writes (lost updates) ---

fn other() -> AgentId {
    "agent-k".parse().unwrap()
}

/// A mark by `by` at `marked_at`, expiring at `expires_at`.
fn stored(
    reference: &str,
    by: &AgentId,
    marked_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
) -> IssueMark {
    IssueMark {
        issue: issue(reference),
        verdict: IssueVerdict::Skip,
        reason: Some(SkipReason::TooLarge),
        note: format!("{by}'s note"),
        seen_updated_at: None,
        seen_comments: None,
        marked_by: by.clone(),
        marked_at,
        expires_at,
    }
}

fn shortlist_by(reference: &str, by: &AgentId, marked_at: DateTime<Utc>) -> IssueMark {
    IssueMark {
        verdict: IssueVerdict::Shortlist,
        reason: None,
        note: format!("{by} shortlists it"),
        ..stored(reference, by, marked_at, None)
    }
}

#[test]
fn keep_others_keeps_live_marks_by_other_agents_and_replaces_own_and_expired() {
    let mut store = Store::memory().unwrap();
    let now = at(10);
    store
        .put_issue_marks(&[
            stored("o/r#1", &other(), at(5), None),
            stored("o/r#2", &agent(), at(5), None),
            stored("o/r#3", &other(), at(2), Some(at(4))),
        ])
        .unwrap();
    let batch = [
        shortlist_by("o/r#1", &agent(), now),
        shortlist_by("o/r#2", &agent(), now),
        shortlist_by("o/r#3", &agent(), now),
        shortlist_by("o/r#4", &agent(), now),
    ];
    let writes = store
        .put_issue_marks_guarded(
            &batch,
            MarkGuard::KeepOthers {
                unchanged_since: None,
            },
            || now,
        )
        .unwrap();
    let written: Vec<bool> = writes.iter().map(|w| w.written).collect();
    assert_eq!(written, [false, true, true, true]);
    let kept = writes[0].previous.as_ref().unwrap();
    assert_eq!(kept.marked_by, "agent-k");
    assert_eq!(kept.verdict, "skip");
    assert_eq!(kept.reason.as_deref(), Some("too_large"));
    assert_eq!(kept.note, "agent-k's note");
    assert_eq!(kept.marked_at, at(5));
    assert!(kept.active);
    assert_eq!(writes[1].previous.as_ref().unwrap().marked_by, "agent-a");
    assert!(!writes[2].previous.as_ref().unwrap().active, "expired");
    assert_eq!(writes[3].previous, None);

    // The kept mark is untouched and has no new history row.
    let one = store.issue_mark(&issue("o/r#1")).unwrap().unwrap();
    assert_eq!(one, stored("o/r#1", &other(), at(5), None));
    assert_eq!(store.issue_mark_history(&issue("o/r#1")).unwrap().len(), 1);
    for reference in ["o/r#2", "o/r#3", "o/r#4"] {
        let mark = store.issue_mark(&issue(reference)).unwrap().unwrap();
        assert_eq!(mark.marked_by, agent(), "{reference}");
        assert_eq!(mark.verdict, IssueVerdict::Shortlist, "{reference}");
    }
    assert_eq!(store.issue_mark_history(&issue("o/r#2")).unwrap().len(), 2);
}

#[test]
fn unchanged_since_keeps_marks_from_one_second_before_it_in_whole_seconds() {
    let marked = at(5) + TimeDelta::milliseconds(700);
    let cases = [
        // (unchanged_since, written)
        (at(5) - TimeDelta::seconds(1), false),
        (at(5), false),
        // Stored marked_at has whole seconds: 12:00:00.700 is stored as 12:00:00.
        (at(5) + TimeDelta::milliseconds(900), false),
        // The one-second margin: a mark stamped just before the read (its
        // writer held the lock across it) is still kept.
        (at(5) + TimeDelta::seconds(1), false),
        (at(5) + TimeDelta::milliseconds(1900), false),
        (at(5) + TimeDelta::seconds(2), true),
    ];
    for (since, expected) in cases {
        let mut store = Store::memory().unwrap();
        store
            .put_issue_mark(&stored("o/r#1", &other(), marked, None))
            .unwrap();
        let writes = store
            .put_issue_marks_guarded(
                &[shortlist_by("o/r#1", &agent(), at(6))],
                MarkGuard::KeepOthers {
                    unchanged_since: Some(since),
                },
                || at(6),
            )
            .unwrap();
        assert_eq!(writes[0].written, expected, "since {since}");
        let by = store
            .issue_mark(&issue("o/r#1"))
            .unwrap()
            .unwrap()
            .marked_by;
        assert_eq!(by == agent(), expected, "since {since}");
    }
}

#[test]
fn overwrite_replaces_any_mark_and_reports_it() {
    let mut store = Store::memory().unwrap();
    store
        .put_issue_mark(&stored("o/r#1", &other(), at(5), None))
        .unwrap();
    let writes = store
        .put_issue_marks_guarded(
            &[shortlist_by("o/r#1", &agent(), at(6))],
            MarkGuard::Overwrite,
            || at(6),
        )
        .unwrap();
    assert!(writes[0].written);
    let previous = writes[0].previous.as_ref().unwrap();
    assert!(previous.is_live_by_other(&agent()));
    assert!(!previous.is_live_by_other(&other()));
    assert_eq!(
        store
            .issue_mark(&issue("o/r#1"))
            .unwrap()
            .unwrap()
            .marked_by,
        agent()
    );
}

/// A store in a file, so a test can write rows this version cannot read.
fn file_store(name: &str) -> (Store, std::path::PathBuf) {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "issue-marks-{name}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("scout.db");
    (Store::open(&db).unwrap(), db)
}

#[test]
fn an_unreadable_mark_is_still_guarded_and_reported_raw() {
    let (mut store, db) = file_store("guard-raw");
    store
        .put_issue_mark(&stored("o/r#1", &other(), at(5), None))
        .unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE issue_marks SET verdict = 'maybe'", [])
        .unwrap();
    assert!(store.issue_mark(&issue("o/r#1")).is_err(), "unreadable");
    let writes = store
        .put_issue_marks_guarded(
            &[shortlist_by("o/r#1", &agent(), at(6))],
            MarkGuard::KeepOthers {
                unchanged_since: None,
            },
            || at(6),
        )
        .unwrap();
    assert!(!writes[0].written);
    assert_eq!(writes[0].previous.as_ref().unwrap().verdict, "maybe");
}

#[test]
fn tolerant_readers_skip_unreadable_rows_and_name_them() {
    let (mut store, db) = file_store("tolerant");
    store
        .put_issue_marks(&[
            stored("o/r#1", &other(), at(5), None),
            stored("o/r#2", &agent(), at(4), None),
        ])
        .unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE issue_marks SET verdict = 'maybe' WHERE issue_ref = 'o/r#1'",
            [],
        )
        .unwrap();
    assert!(store.issue_marks(&IssueMarkFilter::default()).is_err());
    let (marks, skipped) = store
        .issue_marks_tolerant(&IssueMarkFilter::default())
        .unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].issue, issue("o/r#2"));
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert!(skipped[0].contains("o/r#1"), "{skipped:?}");
    assert!(skipped[0].contains("maybe"), "{skipped:?}");
    let (statuses, skipped) = store
        .issue_mark_statuses_tolerant(&IssueMarkFilter::default(), at(6))
        .unwrap();
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].active);
    assert_eq!(skipped.len(), 1);
}

// --- commit-time stamp ---

#[test]
fn a_guarded_write_is_stamped_at_commit_time_so_a_slow_writer_is_kept() {
    let mut store = Store::memory().unwrap();
    // agent-k prepared its mark at 12:00 on day 5 (process start) with an
    // index snapshot, but only commits on day 7, after agent-a read on day 6.
    let prepared = IssueMark {
        seen_updated_at: Some(at(1)),
        seen_comments: Some(3),
        ..stored("o/r#1", &other(), at(5), None)
    };
    let writes = store
        .put_issue_marks_guarded(
            &[prepared],
            MarkGuard::KeepOthers {
                unchanged_since: None,
            },
            || at(7),
        )
        .unwrap();
    assert_eq!(writes[0].mark.marked_at, at(7), "stamped at commit");
    let mark = store.issue_mark(&issue("o/r#1")).unwrap().unwrap();
    assert_eq!(mark.marked_at, at(7));
    // The snapshot is the issue as indexed when the mark was prepared.
    assert_eq!(mark.seen_updated_at, Some(at(1)));
    assert_eq!(mark.seen_comments, Some(3));
    // The history row carries the same time, inside and out.
    let history = store.issue_mark_history(&issue("o/r#1")).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].at, at(7));
    assert_eq!(history[0].mark.as_ref().unwrap().marked_at, at(7));

    // agent-a read on day 6: agent-k's mark was committed after that read.
    let writes = store
        .put_issue_marks_guarded(
            &[shortlist_by("o/r#1", &agent(), at(6))],
            MarkGuard::KeepOthers {
                unchanged_since: Some(at(6)),
            },
            || at(8),
        )
        .unwrap();
    assert!(!writes[0].written, "kept: committed after the read");
    assert_eq!(
        store
            .issue_mark(&issue("o/r#1"))
            .unwrap()
            .unwrap()
            .marked_by,
        other()
    );
}

#[test]
fn a_mark_expiring_exactly_at_the_commit_time_counts_as_expired() {
    for (commit, written) in [(at(6) - TimeDelta::seconds(1), false), (at(6), true)] {
        let mut store = Store::memory().unwrap();
        store
            .put_issue_mark(&stored("o/r#1", &other(), at(5), Some(at(6))))
            .unwrap();
        let writes = store
            .put_issue_marks_guarded(
                &[shortlist_by("o/r#1", &agent(), at(5))],
                MarkGuard::KeepOthers {
                    unchanged_since: None,
                },
                || commit,
            )
            .unwrap();
        let previous = writes[0].previous.as_ref().unwrap();
        assert_eq!(previous.active, !written, "commit {commit}");
        assert_eq!(writes[0].written, written, "commit {commit}");
        // The same boundary as `IssueMarkFilter::active_at` and `is_active`.
        let mark = stored("o/r#1", &other(), at(5), Some(at(6)));
        assert_eq!(mark.is_active(commit), !written, "commit {commit}");
    }
    let mut store = Store::memory().unwrap();
    store
        .put_issue_mark(&stored("o/r#1", &other(), at(5), Some(at(6))))
        .unwrap();
    let active = store
        .issue_marks(&IssueMarkFilter {
            active_at: Some(at(6)),
            ..IssueMarkFilter::default()
        })
        .unwrap();
    assert!(active.is_empty(), "expired at exactly at(6)");
}

#[test]
fn a_mark_whose_expiry_passed_before_the_commit_writes_nothing() {
    let mut store = Store::memory().unwrap();
    let expiring = stored("o/r#1", &agent(), at(5), Some(at(6)));
    let error = store
        .put_issue_marks_guarded(
            &[shortlist_by("o/r#2", &agent(), at(5)), expiring],
            MarkGuard::Overwrite,
            || at(7),
        )
        .unwrap_err();
    assert!(
        matches!(ScoutError::find(&error), Some(ScoutError::Usage(_))),
        "{error:#}"
    );
    assert!(store
        .issue_marks(&IssueMarkFilter::default())
        .unwrap()
        .is_empty());
}
