//! Command logic against a fake GitHub: what agents see once marks exist.

use super::*;
use std::cell::{Cell, RefCell};

#[derive(Default)]
struct FakeApi {
    rest: RefCell<Vec<Value>>,
    graphql: RefCell<Vec<Value>>,
    calls: Cell<usize>,
}

impl gh::Api for FakeApi {
    fn rest_get(&self, _path: &str, _params: &[(&str, String)]) -> Result<Value> {
        self.calls.set(self.calls.get() + 1);
        Ok(self.rest.borrow_mut().remove(0))
    }
    fn graphql(&self, _query: &str, _vars: &Value) -> Result<(Value, Vec<gh::GraphqlError>)> {
        self.calls.set(self.calls.get() + 1);
        gh::split_graphql(self.graphql.borrow_mut().remove(0))
    }
}

/// A fresh database path; a second connection to it can age rows.
fn db_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("contrib-scout-app-{name}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("state.db");
    let _ = std::fs::remove_file(&path);
    path
}

fn store(name: &str) -> Store {
    Store::open(&db_path(name)).unwrap()
}

fn issue_node(number: u64, updated: &str) -> Value {
    json!({
        "number": number, "title": format!("issue {number}"), "url": "u",
        "createdAt": "2020-01-01T00:00:00Z", "updatedAt": updated,
        "author": {"login": "a"}, "labels": {"nodes": [{"name": "bug"}]},
        "assignees": {"nodes": []}, "comments": {"totalCount": 0},
        "closedByPullRequestsReferences": {"nodes": [{"number": 9, "url": "p", "state": "OPEN", "isDraft": false, "author": {"login": "b"}}]},
        "bodyText": "x".repeat(500),
    })
}

fn issues_page(nodes: Vec<Value>, next: Option<&str>) -> Value {
    json!({"data": {"repository": {"nameWithOwner": "o/r", "isArchived": false, "issues": {
        "totalCount": 3,
        "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
        "nodes": nodes,
    }}}})
}

#[test]
fn issues_split_by_mark_and_come_from_cache() {
    let mut store = store("issues");
    let api = FakeApi::default();
    api.graphql.borrow_mut().extend([
        issues_page(
            vec![
                issue_node(1, "2020-01-01T00:00:00Z"),
                issue_node(2, "2020-01-01T00:00:00Z"),
            ],
            Some("c1"),
        ),
        issues_page(vec![issue_node(3, "2999-01-01T00:00:00Z")], None),
        counts_page(&[1, 2, 3]),
    ]);
    let repo: Repo = "o/r".parse().unwrap();
    store
        .set_marks(
            &["o/r#2".parse().unwrap(), "o/r#3".parse().unwrap()],
            Status::Skip,
            "taken",
            &[],
            "x",
            false,
        )
        .unwrap();

    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&repo, 100)
    .unwrap();
    assert_eq!(
        api.calls.get(),
        3,
        "two pages and one batched history count"
    );
    assert_eq!(out["listed"], 3);
    assert_eq!(out["unmarked"][0]["number"], 1);
    assert_eq!(out["unmarked"][0]["linked_prs"][0]["number"], 9);
    assert!(
        out["unmarked"][0]["excerpt"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= github::EXCERPT_CHARS + 1
    );
    assert_eq!(out["marked"][0]["number"], 2);
    assert_eq!(out["marked"][0]["note"], "taken");
    // #3 was updated on GitHub after it was marked.
    assert_eq!(out["changed_since_marked"][0]["number"], 3);
    assert_eq!(out["changed_since_marked"][0]["mark"]["status"], "skip");

    // A second agent: no request, same answer, and the new mark shows up.
    store
        .set_marks(
            &["o/r#1".parse().unwrap()],
            Status::Wip,
            "",
            &[],
            "y",
            false,
        )
        .unwrap();
    let again = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&repo, 100)
    .unwrap();
    assert_eq!(api.calls.get(), 3);
    assert_eq!(again["meta"]["cached"], true);
    assert_eq!(again["unmarked_total"], 0);
    assert_eq!(again["marked"].as_array().unwrap().len(), 2);
}

#[test]
fn search_annotates_and_hides() {
    let mut store = store("search");
    let api = FakeApi::default();
    let page = json!({"total_count": 3, "items": [
        {"full_name": "A/Skipped", "pushed_at": "2999-01-01T00:00:00Z"},
        {"full_name": "a/good"},
        {"full_name": "a/new"},
    ]});
    api.rest.borrow_mut().extend([page.clone(), page]);
    store
        .set_marks(
            &["a/skipped".parse().unwrap()],
            Status::Skip,
            "no AI PRs",
            &[],
            "x",
            false,
        )
        .unwrap();
    store
        .set_marks(
            &["a/good".parse().unwrap()],
            Status::Info,
            "AI ok with human review",
            &[],
            "x",
            false,
        )
        .unwrap();
    let args = |hide| SearchArgs {
        query: vec!["q".into()],
        limit: 30,
        sort: None,
        hide_marked: hide,
    };

    let all = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .search(args(false), false)
    .unwrap();
    assert_eq!(all["items"][0]["mark"]["note"], "no AI PRs");
    assert_eq!(all["items"][2]["mark"], Value::Null);

    // A newer push does not lift a repository mark; info never hides.
    let shown = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .search(args(true), false)
    .unwrap();
    assert_eq!(shown["hidden_marked"], 1);
    let names: Vec<&str> = shown["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["repo"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a/good", "a/new"]);
    assert_eq!(api.calls.get(), 1, "same query served from cache");
}

#[test]
fn policy_reads_repo_and_org_files() {
    let mut store = store("policy");
    let api = FakeApi::default();
    api.graphql.borrow_mut().extend([
        json!({
            "data": {
                "repository": {"nameWithOwner": "o/r", "isArchived": false,
                    "root": {"entries": [{"name": "README.md", "type": "blob"}, {"name": "AGENTS.md", "type": "blob"}]},
                    "github": {"entries": [{"name": "CONTRIBUTING.md", "type": "blob"}, {"name": "ISSUE_TEMPLATE", "type": "tree"}]},
                    "docs": null},
                "org": null
            },
            "errors": [{"type": "NOT_FOUND", "path": ["org"], "message": "no .github"}]
        }),
        json!({"data": {
            "f0": {"object": {"text": "# R
no contributing section here", "byteSize": 30, "isBinary": false}},
            "f1": {"object": {"text": "be nice", "byteSize": 7, "isBinary": false}},
            "f2": {"object": {"text": "No AI PRs. See [rules](docs/ai.md).", "byteSize": 36, "isBinary": false}},
        }}),
    ]);
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .policy(&"o/r".parse().unwrap(), &[], false)
    .unwrap();
    let files = out["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["path"], "AGENTS.md");
    assert_eq!(files[1]["path"], ".github/CONTRIBUTING.md");
    assert_eq!(files[1]["text"], "No AI PRs. See [rules](docs/ai.md).");
    assert_eq!(files[1]["file_bytes"], 36);
    // A README without a Contributing section is left out; links are listed.
    assert_eq!(out["links"], json!([".github/docs/ai.md"]));
    assert!(out["searched"].as_str().unwrap().contains("o/.github"));
}

#[test]
fn missing_repo_is_an_error() {
    let mut store = store("missing");
    let api = FakeApi::default();
    api.graphql.borrow_mut().push(json!({
        "data": {"repository": null},
        "errors": [{"type": "NOT_FOUND", "path": ["repository"], "message": "Could not resolve to a Repository"}]
    }));
    let error = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&"o/gone".parse().unwrap(), 10)
    .unwrap_err();
    assert!(error.to_string().contains("Could not resolve"));
}

#[test]
fn skip_needs_a_note() {
    let mut store = store("note");
    let api = FakeApi::default();
    let mark = |status, note: &str| Command::Mark {
        targets: vec!["o/r".parse().unwrap()],
        status,
        note: note.into(),
        tags: vec!["AI:Banned".into(), "ai:banned".into()],
    };
    let app = App {
        store: &mut store,
        api: &api,
        refresh: false,
    };
    assert!(app.dispatch(mark(Status::Skip, "  "), "a").is_err());
    let app = App {
        store: &mut store,
        api: &api,
        refresh: false,
    };
    assert!(app.dispatch(mark(Status::Skip, "a\nb"), "a").is_err());
    let app = App {
        store: &mut store,
        api: &api,
        refresh: false,
    };
    let out = app.dispatch(mark(Status::Wip, ""), "a").unwrap();
    assert_eq!(out["marked"][0], "o/r");
    assert_eq!(out["tags"], json!(["ai:banned"]));
    let app = App {
        store: &mut store,
        api: &api,
        refresh: false,
    };
    assert!(
        app.dispatch(mark(Status::Info, ""), "a").is_err(),
        "info needs a note too"
    );
}

#[test]
fn marking_needs_an_agent_name() {
    let mut store = store("anon");
    let api = FakeApi::default();
    let command = || Command::Mark {
        targets: vec!["o/r".parse().unwrap()],
        status: Status::Wip,
        note: String::new(),
        tags: vec![],
    };
    for bad in ["", "  ", "\t", "a\nb"] {
        let app = App {
            store: &mut store,
            api: &api,
            refresh: false,
        };
        assert!(app.dispatch(command(), bad).is_err(), "{bad:?} accepted");
    }
    assert!(store.marks(None).unwrap().is_empty());
    // Reads need no name; a name is recorded trimmed.
    let app = App {
        store: &mut store,
        api: &api,
        refresh: false,
    };
    assert!(app.dispatch(Command::Tags, "").is_ok());
    let app = App {
        store: &mut store,
        api: &api,
        refresh: false,
    };
    assert_eq!(app.dispatch(command(), " a ").unwrap()["agent"], "a");
}

#[test]
fn agent_has_no_default() {
    let cli = Cli::try_parse_from(["contrib-scout", "--db", "x", "tags"]).unwrap();
    // Without CONTRIB_SCOUT_AGENT in the test environment there is no name.
    if std::env::var_os("CONTRIB_SCOUT_AGENT").is_none() {
        assert_eq!(cli.agent, None);
    }
    use clap::CommandFactory;
    let help = Cli::command().render_help().to_string();
    assert!(!help.contains("anonymous"), "{help}");
}

#[test]
fn new_tags_get_hints_but_are_written() {
    let mut counts = BTreeMap::new();
    counts.insert("ai:agent-guide".to_owned(), 5);
    counts.insert("ai:no-policy".to_owned(), 21);
    counts.insert("issue:assigned".to_owned(), 30);
    let tags = vec!["ai:agent-docs".to_owned(), "ai:no-policy".to_owned()];
    let hints = tag_hints(&tags, &counts);
    assert_eq!(hints.len(), 1, "only the unseen tag gets a hint");
    assert_eq!(hints[0]["tag"], "ai:agent-docs");
    assert_eq!(hints[0]["similar"], json!(["ai:agent-guide"]));

    let mut counts = BTreeMap::new();
    for existing in [
        "ai:disclose",
        "ai:human-review-required",
        "ai:banned",
        "issue:assigned",
        "issue:needs-postgres",
    ] {
        counts.insert(existing.to_owned(), 1);
    }
    let hints = tag_hints(&["ai:disclosure-required".to_owned()], &counts);
    assert_eq!(
        hints,
        [json!({"tag": "ai:disclosure-required", "similar": ["ai:disclose"]})]
    );
    for unrelated in [
        "ai:allowed",
        "ai:no-policy",
        "issue:docs",
        "issue:needs-java-client",
        "repo:archived",
    ] {
        assert!(
            tag_hints(&[unrelated.to_owned()], &counts).is_empty(),
            "{unrelated} is not like any existing tag"
        );
    }

    let mut store = store("hints");
    let api = FakeApi::default();
    store
        .set_marks(
            &["o/a".parse().unwrap()],
            Status::Info,
            "x",
            &["ai:agent-guide".into()],
            "a",
            false,
        )
        .unwrap();
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .dispatch(
        Command::Mark {
            targets: vec!["o/b".parse().unwrap()],
            status: Status::Info,
            note: "y".into(),
            tags: vec!["ai:agent-docs".into()],
        },
        "b",
    )
    .unwrap();
    assert_eq!(out["tags"], json!(["ai:agent-docs"]));
    assert_eq!(out["new_tags"][0]["similar"][0], "ai:agent-guide");
}

fn readme_listing() -> Value {
    json!({
        "data": {
            "repository": {"nameWithOwner": "o/r", "isArchived": false,
                "root": {"entries": [{"name": "README.md", "type": "blob"}, {"name": "CONTRIBUTING.md", "type": "blob"}]},
                "github": null, "docs": null},
            "org": null
        },
        "errors": [{"type": "NOT_FOUND", "path": ["org"], "message": "no .github"}]
    })
}

#[test]
fn failed_policy_read_is_an_error_and_not_cached() {
    let mut store = store("policy-error");
    let api = FakeApi::default();
    api.graphql.borrow_mut().extend([
        readme_listing(),
        // CONTRIBUTING.md (f1) failed to load: partial data plus an error.
        json!({
            "data": {"f0": {"object": {"text": "# R", "byteSize": 3, "isBinary": false}}, "f1": null},
            "errors": [{"type": "INTERNAL", "path": ["f1"], "message": "timeout"}]
        }),
        readme_listing(),
        json!({"data": {
            "f0": {"object": {"text": "# R", "byteSize": 3, "isBinary": false}},
            "f1": {"object": {"text": "No AI PRs.", "byteSize": 10, "isBinary": false}},
        }}),
    ]);
    let error = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .policy(&"o/r".parse().unwrap(), &[], false)
    .unwrap_err();
    assert!(error.to_string().contains("timeout"), "{error}");
    // Nothing was cached: the next call asks GitHub again and gets the file.
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .policy(&"o/r".parse().unwrap(), &[], false)
    .unwrap();
    assert_eq!(api.calls.get(), 4);
    assert_eq!(out["files"][0]["text"], "No AI PRs.");
}

#[test]
fn listing_errors_other_than_a_missing_org_repo_fail() {
    let mut store = store("policy-list-error");
    let api = FakeApi::default();
    api.graphql.borrow_mut().push(json!({
        "data": {"repository": {"nameWithOwner": "o/r", "isArchived": false, "root": null, "github": null, "docs": null}, "org": null},
        "errors": [{"type": "RATE_LIMITED", "path": ["org"], "message": "slow down"}]
    }));
    let error = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .policy(&"o/r".parse().unwrap(), &[], false)
    .unwrap_err();
    assert!(error.to_string().contains("slow down"), "{error}");
}

#[test]
fn explicit_readme_path_returns_the_whole_file() {
    let mut store = store("policy-readme");
    let api = FakeApi::default();
    let readme = "# Tool\nAI-generated PRs are not accepted.\n## Install\nx";
    api.graphql.borrow_mut().extend([
        readme_listing(),
        json!({"data": {
            "f0": {"object": {"text": readme, "byteSize": 50, "isBinary": false}},
            "f1": {"object": {"text": "be nice", "byteSize": 7, "isBinary": false}},
        }}),
    ]);
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .policy(&"o/r".parse().unwrap(), &["README.md".into()], false)
    .unwrap();
    let files = out["files"].as_array().unwrap();
    // Without a Contributing heading the README would be left out; asked for
    // by name, it comes back whole.
    assert_eq!(files[0]["path"], "README.md");
    assert_eq!(files[0]["text"], readme);
    assert_eq!(files[0]["section"], Value::Null);
}

#[test]
fn update_after_the_cached_copy_counts_as_changed() {
    let path = db_path("stale-snapshot");
    let mut store = Store::open(&path).unwrap();
    let api = FakeApi::default();
    let updated = (Utc::now() - chrono::TimeDelta::minutes(5))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    api.graphql.borrow_mut().push(issues_page(
        vec![
            issue_node(1, &updated),
            issue_node(2, "2020-01-01T00:00:00Z"),
        ],
        None,
    ));
    let repo: Repo = "o/r".parse().unwrap();
    let app = |store: &mut Store| {
        App {
            store,
            api: &api,
            refresh: false,
        }
        .issues(&repo, 20)
        .unwrap()
    };
    api.graphql.borrow_mut().push(counts_page(&[1, 2]));
    app(&mut store);
    // The list the agent judged was fetched 10 minutes ago, before #1 changed;
    // the mark itself comes after the change.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE cache SET fetched_at = ?1",
            [Utc::now().timestamp_millis() - 600_000],
        )
        .unwrap();
    store
        .set_marks(
            &["o/r#1".parse().unwrap(), "o/r#2".parse().unwrap()],
            Status::Skip,
            "taken",
            &[],
            "a",
            false,
        )
        .unwrap();
    let out = app(&mut store);
    assert_eq!(api.calls.get(), 2, "same cached list and counts");
    assert_eq!(out["changed_since_marked"][0]["number"], 1);
    assert_eq!(out["marked"][0]["number"], 2);
    assert_eq!(out["changed_since_marked"].as_array().unwrap().len(), 1);
}

#[test]
fn a_copy_too_old_to_be_served_does_not_date_a_new_mark() {
    let path = db_path("stale-row");
    let mut store = Store::open(&path).unwrap();
    let api = FakeApi::default();
    // Updated yesterday; the only cached list is five days old.
    let updated = (Utc::now() - chrono::TimeDelta::days(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let page = || issues_page(vec![issue_node(1, &updated)], None);
    api.graphql
        .borrow_mut()
        .extend([page(), counts_page(&[1]), page(), counts_page(&[1])]);
    let repo: Repo = "o/r".parse().unwrap();
    let app = |store: &mut Store| {
        App {
            store,
            api: &api,
            refresh: false,
        }
        .issues(&repo, 20)
        .unwrap()
    };
    app(&mut store);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE cache SET fetched_at = ?1",
            [Utc::now().timestamp_millis() - 5 * 86_400_000],
        )
        .unwrap();
    // Marked today (say from a search result), without a fresh list.
    store
        .set_marks(
            &["o/r#1".parse().unwrap()],
            Status::Skip,
            "taken",
            &[],
            "a",
            false,
        )
        .unwrap();
    let out = app(&mut store);
    assert_eq!(
        api.calls.get(),
        4,
        "the old list and counts were fetched again"
    );
    assert_eq!(out["marked"][0]["number"], 1, "{out}");
    assert!(out["changed_since_marked"].as_array().unwrap().is_empty());
}

#[test]
fn issue_detail_refreshes_legacy_cache_once() {
    let mut store = store("issue-cache-upgrade");
    let target: Target = "o/r#1".parse().unwrap();
    let key = format!("issue:{target}");
    store
        .fetch(&key, ISSUE_TTL, false, || {
            Ok(json!({
                "number": 1,
                "title": "cached issue",
                "mentioned_in_prs": [{"number": 9, "url": "p"}],
            }))
        })
        .unwrap();

    let api = FakeApi::default();
    let mut issue = issue_node(1, "2020-01-01T00:00:00Z");
    issue["__typename"] = json!("Issue");
    api.graphql.borrow_mut().push(json!({
        "data": {"repository": {"nameWithOwner": "o/r", "issueOrPullRequest": issue}},
    }));
    let mut run = || {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .issue(&target)
        .unwrap()
    };

    let fresh = run();
    assert_eq!(fresh["meta"]["cached"], false);
    assert_eq!(fresh["issue"]["title"], "issue 1");
    for field in ["closed_unmerged_prs", "merged_prs", "cross_referenced_prs"] {
        assert!(fresh["issue"][field].is_array(), "missing {field}");
    }

    let cached = run();
    assert_eq!(cached["meta"]["cached"], true);
    assert_eq!(cached["issue"], fresh["issue"]);
    assert_eq!(api.calls.get(), 1);
}

#[test]
fn a_mark_is_dated_by_the_oldest_copy_still_served() {
    let path = db_path("oldest-copy");
    let mut store = Store::open(&path).unwrap();
    let now = Utc::now().timestamp_millis();
    let minutes = |n: i64| now - n * 60_000;
    let conn = rusqlite::Connection::open(&path).unwrap();
    let put = |key: &str, fetched_at: i64| {
        conn.execute(
            "INSERT OR REPLACE INTO cache (key, value, fetched_at) VALUES (?1, '{}', ?2)",
            rusqlite::params![key, fetched_at],
        )
        .unwrap();
    };
    let seen = |store: &mut Store| {
        let target: Target = "o/r#1".parse().unwrap();
        store
            .set_marks(
                std::slice::from_ref(&target),
                Status::Skip,
                "taken",
                &[],
                "a",
                false,
            )
            .unwrap();
        store.mark(&target).unwrap().unwrap().seen_at.unwrap()
    };
    // The agent may have read the issue's own copy, eight minutes old, and
    // not the list another agent fetched a minute ago.
    put("issue:o/r#1", minutes(8));
    put("issues:o/r", minutes(1));
    assert_eq!(seen(&mut store).timestamp(), minutes(8) / 1000);
    // A copy past its lifetime (ten minutes for an issue) is not counted.
    put("issue:o/r#1", minutes(11));
    assert_eq!(seen(&mut store).timestamp(), minutes(1) / 1000);
}

fn marks_query(targets: &[&str], by: Option<&str>, status: Option<Status>) -> Command {
    Command::Marks {
        targets: targets.iter().map(|t| t.parse().unwrap()).collect(),
        repo: None,
        by: by.map(str::to_owned),
        status,
        tag: None,
        limit: 100,
    }
}

#[test]
fn expired_claims_are_flagged_and_free() {
    let path = db_path("expired-flag");
    let mut store = Store::open(&path).unwrap();
    let api = FakeApi::default();
    store
        .set_marks(
            &["o/a".parse().unwrap(), "o/b".parse().unwrap()],
            Status::Wip,
            "",
            &[],
            "a",
            true,
        )
        .unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE marks SET marked_at = marked_at - ?1 WHERE repo = 'o/a'",
            [store::WIP_TTL_SECS + 1],
        )
        .unwrap();
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .dispatch(marks_query(&["o/a", "o/b", "o/c"], None, None), "")
    .unwrap();
    let marks = out["marks"].as_array().unwrap();
    let a = marks.iter().find(|m| m["target"] == "o/a").unwrap();
    let b = marks.iter().find(|m| m["target"] == "o/b").unwrap();
    assert_eq!(a["expired"], true);
    assert_eq!(b.get("expired"), None, "a live claim carries no flag");
    assert_eq!(out["unmarked"], json!(["o/a", "o/c"]));
}

#[test]
fn filtered_marks_keep_unmarked_truthful() {
    let mut store = store("filtered-unmarked");
    let api = FakeApi::default();
    store
        .set_marks(
            &["o/a".parse().unwrap()],
            Status::Skip,
            "no PRs",
            &["pr:not-accepted".into()],
            "a",
            false,
        )
        .unwrap();
    for query in [
        marks_query(&["o/a", "o/b#3"], Some("b"), None),
        marks_query(&["o/a", "o/b#3"], None, Some(Status::Info)),
        Command::Marks {
            targets: vec!["o/a".parse().unwrap(), "o/b#3".parse().unwrap()],
            repo: Some("o/b".parse().unwrap()),
            by: None,
            status: None,
            tag: Some("ai:banned".into()),
            limit: 100,
        },
    ] {
        let out = App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .dispatch(query, "")
        .unwrap();
        assert_eq!(out["marks"], json!([]));
        assert_eq!(out["unmarked"], json!(["o/b#3"]), "o/a is marked by a");
    }
}

#[test]
fn duplicate_targets_are_processed_once() {
    let mut store = store("duplicates");
    let api = FakeApi::default();
    let targets = || -> Vec<Target> {
        [
            "o/r#5",
            "O/R#5",
            "https://github.com/o/r/issues/5#issuecomment-1",
            "o/r",
        ]
        .iter()
        .map(|t| t.parse().unwrap())
        .collect()
    };
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .dispatch(
        Command::Mark {
            targets: targets(),
            status: Status::Skip,
            note: "taken".into(),
            tags: vec![],
        },
        "a",
    )
    .unwrap();
    assert_eq!(out["marked"], json!(["o/r#5", "o/r"]));
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .dispatch(Command::Unmark { targets: targets() }, "b")
    .unwrap();
    assert_eq!(out["unmarked"], json!(["o/r#5", "o/r"]));
    assert_eq!(out["removed"][0]["agent"], "a");
    assert_eq!(out["removed"][0]["note"], "taken");
    assert_eq!(out["held_by_others"], json!([]));
}

/// Parses as `main` does.
fn parse(argv: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(escape_search_words(
        argv.iter().map(OsString::from).collect(),
    ))
}

fn search_args(argv: &[&str]) -> (SearchArgs, Cli) {
    let mut cli = parse(argv).unwrap();
    let args = match &mut cli.command {
        Command::Search {
            what: SearchKind::Issues(args),
        } => SearchArgs {
            query: std::mem::take(&mut args.query),
            limit: args.limit,
            sort: args.sort.take(),
            hide_marked: args.hide_marked,
        },
        _ => panic!("not search issues"),
    };
    (args, cli)
}

#[test]
fn search_query_words_may_start_with_a_hyphen() {
    for argv in [
        // Flags before the query.
        [
            "cs",
            "--refresh",
            "search",
            "issues",
            "--limit",
            "5",
            "--sort",
            "updated",
            "--hide-marked",
            "repo:x/y",
            "-label:bug",
            "--agent",
            "a",
        ],
        // Flags after the query.
        [
            "cs",
            "search",
            "issues",
            "repo:x/y",
            "-label:bug",
            "--limit",
            "5",
            "--sort",
            "updated",
            "--hide-marked",
            "--refresh",
            "--agent",
            "a",
        ],
    ] {
        let (args, cli) = search_args(&argv);
        assert_eq!(args.query, ["repo:x/y", "-label:bug"], "{argv:?}");
        assert_eq!(args.limit, 5);
        assert_eq!(args.sort.as_deref(), Some("updated"));
        assert!(args.hide_marked && cli.refresh);
        assert_eq!(cli.agent.as_deref(), Some("a"));
    }
    // Global flags before the subcommand, `=` forms, and an explicit `--`.
    let (args, cli) = search_args(&[
        "cs",
        "--db",
        "x.db",
        "search",
        "issues",
        "-label:bug",
        "--limit=7",
        "--",
        "-is:pr",
    ]);
    assert_eq!(args.query, ["-label:bug", "-is:pr"]);
    assert_eq!((args.limit, cli.db.unwrap()), (7, PathBuf::from("x.db")));
    // Global flags between `search` and its kind.
    let (args, cli) = search_args(&[
        "cs",
        "search",
        "--db",
        "x.db",
        "--refresh",
        "issues",
        "-label:bug",
        "q",
    ]);
    assert_eq!(args.query, ["-label:bug", "q"]);
    assert!(cli.refresh && cli.db.is_some());
    // An unknown flag is still an error, not a query word; help still works.
    assert!(parse(&["cs", "search", "issues", "q", "--nope"]).is_err());
    let help = parse(&["cs", "search", "issues", "-label:bug", "--help"]).err();
    assert_eq!(help.unwrap().kind(), ErrorKind::DisplayHelp);
    // Other commands are left alone.
    assert!(parse(&["cs", "marks", "-x"]).is_err());
}

#[test]
fn usage_errors_are_one_json_message() {
    let error = |argv: &[&str]| usage_error(&parse(argv).err().unwrap());
    let unknown = error(&["cs", "marks", "--nope"]);
    assert!(
        unknown.contains("unexpected argument '--nope'"),
        "{unknown}"
    );
    assert!(!unknown.contains("Usage:") && !unknown.contains('\u{1b}'));
    let status = error(&["cs", "mark", "o/r", "--status", "done"]);
    assert!(status.contains("invalid value 'done'"), "{status}");
    let target = error(&["cs", "issue", "nope"]);
    assert!(target.contains("expected owner/repo"), "{target}");
    for missing in [&["cs"][..], &["cs", "--db", "x"], &["cs", "search"]] {
        let message = error(missing);
        assert!(message.contains("subcommand"), "{message}");
        assert!(!message.contains("Search GitHub"), "{message}");
    }
    let removed = error(&["cs", "sync"]);
    assert!(
        removed
            .ends_with("(contrib-scout 0.3 replaced the 0.2 commands; run contrib-scout --help)"),
        "{removed}"
    );
    assert!(!error(&["cs", "frobnicate"]).contains("0.2 commands"));
    for shown in [["cs", "--help"], ["cs", "--version"]] {
        let kind = parse(&shown).err().unwrap().kind();
        assert!(matches!(
            kind,
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
        ));
    }
}

#[test]
fn search_cache_key_uses_the_limit_sent() {
    let mut store = store("search-key");
    let api = FakeApi::default();
    api.rest
        .borrow_mut()
        .push(json!({"total_count": 0, "items": []}));
    for limit in [100, 500] {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .search(
            SearchArgs {
                query: vec!["q".into()],
                limit,
                sort: None,
                hide_marked: false,
            },
            true,
        )
        .unwrap();
    }
    assert_eq!(
        api.calls.get(),
        1,
        "--limit 500 sends what --limit 100 sent"
    );
}

#[test]
fn marks_limit_keeps_the_total() {
    let mut store = store("marks-limit");
    let api = FakeApi::default();
    let targets: Vec<Target> = (1..=5)
        .map(|n| format!("o/r#{n}").parse().unwrap())
        .collect();
    store
        .set_marks(&targets, Status::Shortlist, "", &[], "a", false)
        .unwrap();
    let mut query = |limit| {
        let mut command = marks_query(&[], None, None);
        if let Command::Marks { limit: l, .. } = &mut command {
            *l = limit;
        }
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .dispatch(command, "")
        .unwrap()
    };
    let two = query(2);
    assert_eq!(two["total"], 5);
    assert_eq!(two["marks"].as_array().unwrap().len(), 2);
    assert_eq!(query(0)["marks"].as_array().unwrap().len(), 5, "0: all");
}

#[test]
fn marked_issue_notes_are_clipped_on_a_char_boundary() {
    let note = "é".repeat(MARKED_NOTE_CHARS + 10);
    let clipped = clip(&note, MARKED_NOTE_CHARS);
    assert_eq!(clipped.chars().count(), MARKED_NOTE_CHARS + 1);
    assert!(clipped.ends_with("é…"));
    assert_eq!(clip("short", MARKED_NOTE_CHARS), "short");

    let mut store = store("clip");
    let api = FakeApi::default();
    api.graphql.borrow_mut().push(issues_page(
        vec![issue_node(1, "2020-01-01T00:00:00Z")],
        None,
    ));
    store
        .set_marks(
            &["o/r#1".parse().unwrap()],
            Status::Skip,
            &note,
            &[],
            "a",
            false,
        )
        .unwrap();
    api.graphql.borrow_mut().push(counts_page(&[1]));
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&"o/r".parse().unwrap(), 20)
    .unwrap();
    assert_eq!(out["marked"][0]["note"], clipped);
    // The whole note stays in the mark itself.
    let full = store.mark(&"o/r#1".parse().unwrap()).unwrap().unwrap();
    assert_eq!(full.note, note);
}

#[test]
fn policy_text_shows_what_the_json_knows() {
    let mut store = store("policy-text");
    store
        .set_marks(
            &["o/r".parse().unwrap()],
            Status::Info,
            "old\x1bnote",
            &[],
            "old\tagent",
            false,
        )
        .unwrap();
    let api = FakeApi::default();
    let mut listing = readme_listing();
    listing["data"]["repository"]["isArchived"] = json!(true);
    listing["data"]["repository"]["pushedAt"] = json!("2021-05-01T00:00:00Z");
    let long = "y".repeat(github::POLICY_TEXT_CHARS + 1);
    api.graphql.borrow_mut().extend([
        listing,
        json!({"data": {
            "f0": {"object": {"text": "# Tool\n## Contributing\nPRs welcome\n## Install\nx", "byteSize": 50, "isBinary": false}},
            "f1": {"object": {"text": long, "byteSize": 100_001, "isBinary": false}},
        }}),
    ]);
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .policy(&"o/r".parse().unwrap(), &[], true)
    .unwrap();
    let text = out.as_str().unwrap();
    assert!(
        text.contains("archived: true, pushed_at: 2021-05-01T00:00:00Z\n"),
        "{text}"
    );
    assert!(
        text.contains("==> o/r/README.md <== (only these sections: Contributing)\n"),
        "{text}"
    );
    assert!(text.contains("==> o/r/CONTRIBUTING.md <== (truncated)\n"));
    assert!(text.contains("by old�agent [] old�note"));
    assert!(!text.contains('\x1b'));
    // The headings that were not returned are still named, so a rule under
    // a heading the matcher does not know is not invisible.
    assert!(
        text.contains("==> README headings <==\nTool | Contributing | Install\n"),
        "{text}"
    );
}

#[test]
fn list_and_search_pass_on_what_github_said_about_the_answer() {
    let mut store = store("answer-facts");
    let api = FakeApi::default();
    // Three open issues, one listed, under a repository that has since moved.
    api.graphql
        .borrow_mut()
        .push(json!({"data": {"repository": {
            "nameWithOwner": "New/Name", "isArchived": false, "hasIssuesEnabled": true,
            "issues": {
                "totalCount": 3,
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": [issue_node(1, "2020-01-01T00:00:00Z")],
            },
        }}}));
    api.graphql.borrow_mut().push(counts_page(&[1]));
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&"o/r".parse().unwrap(), 20)
    .unwrap();
    assert_eq!(out["capped"], json!(true));
    assert_eq!(out["order"], json!("updated_at desc"));
    assert_eq!(out["issues_enabled"], json!(true));
    assert_eq!(out["moved_to"], json!("new/name"));

    api.rest
        .borrow_mut()
        .push(json!({"total_count": 9, "incomplete_results": true, "items": []}));
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .search(
        SearchArgs {
            query: vec!["q".into()],
            limit: 30,
            sort: None,
            hide_marked: false,
        },
        true,
    )
    .unwrap();
    assert_eq!(out["incomplete"], json!(true));
}

#[test]
fn policy_urls_keep_their_refs_separate_in_the_cache() {
    let mut store = store("policy-url-refs");
    let api = FakeApi::default();
    let repo = "o/r".parse().unwrap();
    let mut listing = readme_listing();
    listing["data"]["repository"]["defaultBranchRef"] = json!({"name":"main"});
    let file =
        json!({"data":{"f0":{"object":{"text":"HEAD content", "byteSize":12, "isBinary":false}}}});
    let mut read = |input: &str, text| {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .policy(&repo, &[input.to_owned()], text)
        .unwrap()
    };
    for git_ref in ["v1.2.3", "main"] {
        api.graphql
            .borrow_mut()
            .extend([listing.clone(), file.clone()]);
        let url = format!("https://github.com/o/r/blob/{git_ref}/CONTRIBUTING.md");
        let answer = read(&url, false);
        let entry = &answer["files"][0];
        assert_eq!(entry["path"], "CONTRIBUTING.md");
        assert_eq!(entry["text"], "HEAD content");
        assert_eq!(entry["from_url"], url);
        if git_ref == "main" {
            assert!(entry.get("ref_ignored").is_none());
        } else {
            assert_eq!(entry["ref_ignored"], git_ref);
            assert!(read(&url, true).as_str().unwrap().contains("Read at HEAD"));
        }
    }
    api.graphql.borrow_mut().extend([listing, file]);
    let plain = read("CONTRIBUTING.md", false);
    assert!(plain["files"][0].get("from_url").is_none());
    assert!(plain["files"][0].get("ref_ignored").is_none());
}

#[test]
fn a_url_is_never_answered_with_another_file() {
    let api = FakeApi::default();
    let mut store = store("url-other-file");
    let repo = "o/r".parse().unwrap();
    let mut listing = readme_listing();
    listing["data"]["repository"]["defaultBranchRef"] = json!({"name":"main"});
    listing["data"]["repository"]["root"]["entries"] = json!([
        {"name": "AGENTS.md", "type": "blob"},
        {"name": "crates", "type": "tree"},
    ]);
    let mut read = |paths: &[&str], blobs: Value| {
        api.graphql
            .borrow_mut()
            .extend([listing.clone(), json!({ "data": blobs })]);
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let answer = App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .policy(&repo, &paths, false)
        .unwrap();
        answer["files"].as_array().unwrap().clone()
    };
    let there = json!({"object":{"text":"FOO", "byteSize":3, "isBinary":false}});
    let folder = json!({"object":{"entries":[{"name":"AGENTS.md","type":"blob","mode":33188}]}});
    let url = "https://github.com/o/r/blob/v1.2.3/crates/foo/AGENTS.md";

    let files = read(&[url], json!({"f0": there, "f1": folder}));
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "crates/foo/AGENTS.md");
    assert_eq!(files[0]["text"], "FOO");
    assert_eq!(files[0]["ref_ignored"], "v1.2.3");

    // Gone at HEAD, with its folder's root still there or not, or a ref with
    // a slash: the listed AGENTS.md is named, not returned.
    for (url, path, git_ref) in [
        (
            "https://github.com/o/r/blob/v1.2.4/crates/foo/AGENTS.md",
            "crates/foo/AGENTS.md",
            "v1.2.4",
        ),
        (
            "https://github.com/o/r/blob/v1.2.3/gone/AGENTS.md",
            "gone/AGENTS.md",
            "v1.2.3",
        ),
        (
            "https://github.com/o/r/blob/release/1.0/AGENTS.md",
            "1.0/AGENTS.md",
            "release",
        ),
    ] {
        let files = read(
            &[url],
            json!({"f0": {"object": null}, "f1": {"object": null}}),
        );
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0]["missing"], true);
        assert_eq!(files[0]["path"], path);
        assert_eq!(files[0]["from_url"], url);
        assert_eq!(files[0]["ref_ignored"], git_ref);
        let note = files[0]["note"].as_str().unwrap();
        assert!(note.contains("may mean AGENTS.md"), "{note}");
    }

    // The same path asked for by name as well is still answered.
    let files = read(
        &["crates/foo/AGENTS.md", url],
        json!({"f0": {"object": null}, "f1": {"object": null}}),
    );
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0]["path"], "crates/foo/AGENTS.md");
    assert_eq!(files[0]["missing"], true);
}

#[test]
fn a_pasted_url_is_stored_without_its_query_and_anchor() {
    let path = db_path("url-query");
    let mut store = Store::open(&path).unwrap();
    let api = FakeApi::default();
    api.graphql.borrow_mut().extend([
        readme_listing(),
        json!({"data": {"f0": {"object": {"text": "x", "byteSize": 1, "isBinary": false}}}}),
    ]);
    let repo: Repo = "o/r".parse().unwrap();
    let url = "https://github.com/o/r/blob/v1/CONTRIBUTING.md";
    for tail in ["?token=SECRET#L10", "#L20", "?plain=1", ""] {
        let answer = App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .policy(&repo, &[format!("{url}{tail}")], false)
        .unwrap();
        assert_eq!(answer["files"][0]["from_url"], url, "{tail}");
    }
    // One listing and one read: every spelling shares the cached answer.
    assert_eq!(api.calls.get(), 2);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let leaks: i64 = conn
        .query_row(
            "SELECT count(*) FROM cache WHERE key || value LIKE '%SECRET%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaks, 0);
}

#[test]
fn policy_says_what_github_says_and_reads_only_the_paths_asked_for() {
    let path = db_path("policy-facts");
    let mut store = Store::open(&path).unwrap();
    let api = FakeApi::default();
    let mut listing = readme_listing();
    listing["data"]["repository"]["description"] = json!("Mirror. Patches go to the list.");
    listing["data"]["repository"]["hasPullRequestsEnabled"] = json!(false);
    listing["data"]["repository"]["hasIssuesEnabled"] = json!(false);
    let file = |text: &str| json!({"object": {"text": text, "byteSize": 9, "isBinary": false}});
    api.graphql.borrow_mut().extend([
        listing.clone(),
        json!({"data": { "f0": file("# R\n## Install\nx"), "f1": file("Send patches.") }}),
        listing,
        json!({"data": { "f0": file("the style") }}),
    ]);
    let repo: Repo = "o/r".parse().unwrap();
    let mut policy = |paths: &[String], text: bool| {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .policy(&repo, paths, text)
    };
    let out = policy(&[], true).unwrap();
    let text = out.as_str().unwrap();
    assert!(
        text.contains("description: Mirror. Patches go to the list.\n"),
        "{text}"
    );
    assert!(
        text.contains("pull requests are turned off on GitHub\n"),
        "{text}"
    );
    assert!(text.contains("issues are turned off on GitHub\n"), "{text}");
    assert!(text.contains("\nfetched: "), "{text}");

    // The file's own GitHub URL is the file; the answer is that file alone.
    let url = "https://github.com/O/R/blob/main/docs/style.md#naming".to_owned();
    let out = policy(&[url], false).unwrap();
    assert_eq!(out["pull_requests"], "disabled");
    assert_eq!(out["files"].as_array().unwrap().len(), 1);
    assert_eq!(out["files"][0]["path"], "docs/style.md");
    assert_eq!(out["files"][0]["text"], "the style");

    // `--path .` (the root folder) is not the plain answer and must not
    // be cached as it.
    let keys: Vec<String> = {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mut statement = conn.prepare("SELECT key FROM cache ORDER BY key").unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().any(|key| key.contains("docs/style.md")));
    api.graphql.borrow_mut().push(
        json!({"data": {"repository": {"nameWithOwner": "o/r", "isArchived": false,
            "root": {"entries": []}, "github": null, "docs": null}, "org": null}}),
    );
    api.graphql.borrow_mut().push(json!({"data": {
        "f0": {"object": {"entries": [{"name": "README.md", "type": "blob"}]}}
    }}));
    let root = policy(&[".".to_owned()], false).unwrap();
    assert_eq!(root["files"][0]["is_directory"], true, "{root}");
    let plain = policy(&[], false).unwrap();
    assert_eq!(plain["files"][0]["path"], "CONTRIBUTING.md", "{plain}");

    // Anything else on the web is not a file of this repository.
    let error = policy(&["https://example.com/rules".to_owned()], false).unwrap_err();
    assert!(error.to_string().contains("open it yourself"), "{error}");

    // A URL's escapes are read: `%23` is a `#` in the file's name, not an anchor.
    api.graphql.borrow_mut().extend([
        readme_listing(),
        json!({"data": { "f0": file("the spec") }}),
    ]);
    let url = "https://github.com/o/r/blob/main/docs/%231%20Style.md#L3".to_owned();
    let out = policy(&[url], false).unwrap();
    assert_eq!(out["files"][0]["path"], "docs/#1 Style.md", "{out}");
    assert_eq!(out["files"][0]["text"], "the spec");
}

#[test]
fn evidence_batch_failure_does_not_poison_list_or_claim() {
    let mut store = store("count-fallback");
    let api = FakeApi::default();
    let repo: Repo = "o/r".parse().unwrap();
    let target = "o/r#2".parse().unwrap();
    store
        .set_marks(
            std::slice::from_ref(&target),
            Status::Wip,
            "",
            &[],
            "reader",
            false,
        )
        .unwrap();
    let before = store.mark(&target).unwrap();
    let nodes = (1..=3)
        .map(|n| issue_node(n, "2020-01-01T00:00:00Z"))
        .collect();
    api.graphql.borrow_mut().extend([
        issues_page(nodes, None),
        json!({"errors":[{"message":"unavailable"}]}),
        counts_page(&[1, 2]),
    ]);
    let mut run = || {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .issues(&repo, 1)
        .unwrap()
    };
    let unavailable = run();
    assert_eq!(unavailable["unmarked_total"], 2);
    assert_eq!(
        unavailable["counts_errors"],
        json!(["GitHub GraphQL error: unavailable"])
    );
    assert_eq!(
        unavailable["unmarked"][0]["closed_unmerged_prs_count_complete"],
        false
    );
    assert!(unavailable["unmarked"][0]["closed_unmerged_prs_count"].is_null());
    assert_eq!(unavailable["marked"][0]["number"], 2);
    let fresh = run();
    assert_eq!(fresh["meta"]["cached"], true);
    assert!(fresh.get("counts_errors").is_none());
    assert_eq!(fresh["marked"][0]["closed_unmerged_prs_count"], 0);
    assert_eq!(fresh["unmarked"][0]["closed_unmerged_prs_count"], 0);
    assert_eq!(run()["unmarked"], fresh["unmarked"]);
    assert_eq!(api.calls.get(), 3);
    assert_eq!(store.mark(&target).unwrap(), before);
}

#[test]
fn evidence_distinct_counts_errors_keep_batch_order() {
    let mut store = store("count-errors");
    let api = FakeApi::default();
    let rows: Vec<_> = (1..=100).map(|n| json!({"number":n})).collect();
    store
        .fetch("issues:o/r", ISSUES_TTL, false, || {
            Ok(json!({"issues":rows}))
        })
        .unwrap();
    for message in ["timeout", "timeout", "API rate limit exceeded", "timeout"] {
        api.graphql
            .borrow_mut()
            .push(json!({"errors":[{"message":message}]}));
    }
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&"o/r".parse().unwrap(), 0)
    .unwrap();
    assert_eq!(
        out["counts_errors"],
        json!([
            "GitHub GraphQL error: timeout",
            "GitHub GraphQL error: API rate limit exceeded"
        ])
    );
    assert_eq!(out["unmarked_total"], 100);
}

fn counts_page(numbers: &[u64]) -> Value {
    let mut aliases = Map::new();
    for (index, number) in numbers.iter().enumerate() {
        aliases.insert(
            format!("i{index}"),
            json!({
                "number":number,"url":format!("https://github.com/o/r/issues/{number}"),
                "allLinks":{"pageInfo":{"hasNextPage":false},"nodes":[]},
                "mentions":{"pageInfo":{"hasPreviousPage":false},"nodes":[]}
            }),
        );
    }
    json!({"data":{"repository":aliases}})
}

#[test]
fn evidence_maintainers_command_retries_partial_and_reuses_bounded_samples() {
    let mut store = store("maintainers");
    let api = FakeApi::default();
    let now = Utc::now();
    let pr = json!({
        "author":{"login":"someone","__typename":"User"}, "authorAssociation":"NONE",
        "createdAt":now,"updatedAt":now,"url":"https://github.com/o/r/pull/1",
        "files":{"pageInfo":{"hasNextPage":false},"nodes":[]},
        "reviews":{"pageInfo":{"hasPreviousPage":false},"nodes":[]}
    });
    let page = json!({"data":{"repository":{
        "pullRequests":{"pageInfo":{"hasNextPage":true},"nodes":vec![pr; 30]},
        "githubOwners":null,"rootOwners":null,"docsOwners":null
    }}});
    let mut partial = page.clone();
    partial["errors"] = json!([{"message":"unavailable", "path":["repository","rootOwners"]}]);
    api.graphql
        .borrow_mut()
        .extend([partial.clone(), page, partial]);
    let mut run = |refresh| {
        let cli = Cli::try_parse_from(["cs", "maintainers", "o/r"]).expect("maintainers command");
        App {
            store: &mut store,
            api: &api,
            refresh,
        }
        .dispatch(cli.command, "")
        .unwrap()
    };
    assert_eq!(run(false)["partial"], true);
    let bounded = run(false);
    assert_eq!(bounded["partial"], false);
    assert_eq!(bounded["complete"], false);
    assert_eq!(bounded["coverage"]["pull_requests_truncated"], true);
    assert_eq!(bounded["repo_mark"], Value::Null);
    assert_eq!(run(false)["meta"]["cached"], true);
    assert_eq!(api.calls.get(), 2);
    assert_eq!(run(true)["partial"], true);
    let cached = run(false);
    assert_eq!(cached["meta"]["cached"], true);
    assert_eq!(cached["coverage"], bounded["coverage"]);
    assert_eq!(api.calls.get(), 3);
}

#[test]
fn evidence_legacy_cache_rows_require_complete_untruncated_data() {
    for (complete, truncated) in [(true, false), (false, false), (true, true)] {
        let mut store = store("legacy-evidence");
        store
            .fetch("maintainers:o/r", ISSUES_TTL, false, || {
                Ok(json!({"complete": complete, "truncated": truncated}))
            })
            .unwrap();
        let api = FakeApi::default();
        api.graphql.borrow_mut().push(json!({"data":{"repository":{
            "pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]},
            "githubOwners":null,"rootOwners":null,"docsOwners":null
        }}}));
        let out = App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .maintainers(&"o/r".parse().unwrap())
        .unwrap();
        assert_eq!(out["partial"], false);
        assert_eq!(out["meta"]["cached"], complete && !truncated);
        assert_eq!(api.calls.get(), usize::from(!complete || truncated));
    }
}

fn maaend_issue(number: u64, pr: u64, linked: bool) -> Value {
    let mut issue = issue_node(number, "2026-01-01T00:00:00Z");
    issue["__typename"] = json!("Issue");
    issue["url"] = json!(format!("https://github.com/MaaEnd/MaaEnd/issues/{number}"));
    issue["closedByPullRequestsReferences"] = json!({"nodes":[]});
    issue["thread"] = json!({"nodes":[]});
    let mut source = json!({"__typename":"PullRequest","number":pr,"state":"CLOSED",
        "repository":{"nameWithOwner":"MaaEnd/MaaEnd"},"url":format!("https://github.com/MaaEnd/MaaEnd/pull/{pr}")});
    if linked {
        issue["allLinks"] = json!({"nodes":[source]});
    } else {
        source["bodyHTML"] = json!(format!(
            "<a href=\"{}\">#{number}</a>",
            issue["url"].as_str().unwrap()
        ));
        issue["mentions"] = json!({"nodes":[{"source":source}]});
    }
    json!({"data":{"repository":{"nameWithOwner":"MaaEnd/MaaEnd","issueOrPullRequest":issue}}})
}

#[test]
fn evidence_shared_history_follows_strong_links_only() {
    let mut store = store("shared-history");
    let api = FakeApi::default();
    let url = "https://github.com/MaaEnd/MaaEnd/pull/7186#issuecomment-6768337568";
    let connection = |nodes: Value| json!({"pageInfo":{"hasPreviousPage":false},"nodes":nodes});
    let history = json!({"data":{"repository":{"pullRequest":{
        "state":"CLOSED","reviews":connection(json!([])),"reviewThreads":connection(json!([])),
        "timelineItems":connection(json!([])),
        "comments":connection(json!([{"author":{"login":"overflow65537","__typename":"User"},
            "authorAssociation":"MEMBER","createdAt":"2026-01-02T00:00:00Z","url":url,
            "body":"我其实不是很推荐改成同时召唤 3 人\n你还是换一个 good first issue 吧（"}]))
    }}}});
    let mut complete = history.clone();
    complete["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"] = json!([{
        "__typename":"ClosedEvent", "actor":{"login":"closer","__typename":"User"},
        "createdAt":"2026-01-03T00:00:00Z","url":"https://github.com/MaaEnd/MaaEnd/pull/7186#event-1"
    }]);
    let mut weak = maaend_issue(7515, 7795, false);
    weak["data"]["repository"]["issueOrPullRequest"]["mentions"]["nodes"][0]["source"]
        ["bodyHTML"] = json!("<a href=\"https://github.com/MaaEnd/MaaEnd/issues/7659\">#7659</a>");
    api.graphql.borrow_mut().extend([
        maaend_issue(3846, 7186, false),
        json!({"errors":[{"message":"permission denied"}]}),
        history,
        complete,
        maaend_issue(6572, 7186, true),
        weak,
    ]);
    let mut run = |number: u64| {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .issue(&format!("MaaEnd/MaaEnd#{number}").parse().unwrap())
        .unwrap()
    };
    let first = run(3846);
    assert_eq!(
        first["issue"]["closed_unmerged_prs"][0]["history"]["complete"],
        false
    );
    assert_eq!(first["issue"]["maintainer_opinions"]["complete"], false);
    let partial = run(3846);
    let history = &partial["issue"]["closed_unmerged_prs"][0]["history"];
    assert_eq!(history["entries"][0]["url"], url);
    assert_eq!(history["complete"], false, "missing close event");
    for number in [3846, 6572] {
        let out = run(number);
        let attempt = &out["issue"]["closed_unmerged_prs"][0];
        assert_eq!(attempt["history"]["entries"][0]["url"], url);
        assert_eq!(attempt["history"]["complete"], true);
        assert_eq!(attempt["history"]["meta"]["cached"], number == 6572);
        let opinion = &out["issue"]["maintainer_opinions"]["entries"][0];
        assert_eq!(opinion["url"], url);
        assert_eq!(opinion["scope"], "implementation");
        assert_eq!(opinion["stance"], "opposition");
    }
    let weak = run(7515);
    assert_eq!(weak["issue"]["cross_referenced_prs"][0]["number"], 7795);
    assert_eq!(weak["issue"]["maintainer_opinions"]["entries"], json!([]));
    assert_eq!(api.calls.get(), 6);
    assert!(store.marks(None).unwrap().is_empty());
}

#[test]
fn evidence_issue_comment_links_survive_normalization() {
    let mut store = store("comment-source");
    let api = FakeApi::default();
    let mut response = maaend_issue(7138, 7334, true);
    let issue = &mut response["data"]["repository"]["issueOrPullRequest"];
    issue["allLinks"] = json!({"nodes":[]});
    issue["comments"]["totalCount"] = json!(1);
    let url = "https://github.com/MaaEnd/MaaEnd/issues/7138#issuecomment-1";
    issue["thread"] = json!({"nodes":[{"author":{"login":"lead","__typename":"User"},
        "authorAssociation":"OWNER","createdAt":"2026-01-02T00:00:00Z","url":url,"body":"Can you clarify?"}]});
    api.graphql.borrow_mut().push(response);
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issue(&"maaend/maaend#7138".parse().unwrap())
    .unwrap();
    assert_eq!(out["issue"]["comments"][0]["url"], url);
    assert_eq!(
        out["issue"]["maintainer_opinions"]["entries"][0]["url"],
        url
    );
}

#[test]
fn evidence_bounded_batches_preserve_list_order_and_unknown_tail() {
    let mut store = store("batch-cap");
    let repo: Repo = "o/r".parse().unwrap();
    let api = FakeApi::default();
    let rows: Vec<_> = (1..=1000).rev().map(|n| json!({"number":n})).collect();
    store
        .fetch("issues:o/r", ISSUES_TTL, false, || {
            Ok(json!({"issues":rows}))
        })
        .unwrap();
    for last in [1000, 975, 950, 925] {
        let mut page = counts_page(&((last - 24)..=last).collect::<Vec<_>>());
        if last == 1000 {
            let links = &mut page["data"]["repository"]["i24"]["allLinks"];
            links["pageInfo"]["hasNextPage"] = json!(true);
            links["nodes"] = (1..=10)
                .map(|number| {
                    json!({
                        "number":number, "state":"CLOSED", "repository":{"nameWithOwner":"o/r"}
                    })
                })
                .collect();
        }
        api.graphql.borrow_mut().push(page);
    }
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&repo, 0)
    .unwrap();
    let shown = out["unmarked"].as_array().unwrap();
    assert_eq!(shown.len(), 1000);
    assert_eq!(shown[0]["closed_unmerged_prs_count"], 10);
    for (index, row) in shown.iter().enumerate() {
        assert_eq!(row["number"], 1000 - index);
        let bounded = index == 0 || index >= 100;
        assert_eq!(row["closed_unmerged_prs_count_complete"], !bounded);
        assert_eq!(row["closed_unmerged_prs_count_truncated"], bounded);
        assert_eq!(row["closed_unmerged_prs_count"].is_null(), index >= 100);
    }
    let again = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issues(&repo, 0)
    .unwrap();
    assert_eq!(again["unmarked"], out["unmarked"]);
    assert_eq!(api.calls.get(), 4);
}

#[test]
fn evidence_legacy_comments_remain_readable_without_inventing_sources() {
    let mut store = store("legacy-comment");
    let api = FakeApi::default();
    let target: Target = "o/r#4".parse().unwrap();
    let comment = json!({"author":"lead","association":"OWNER","created_at":"2026-01-01T00:00:00Z","body":"I support this feature.","bot":false});
    store
        .fetch("issue:o/r#4", ISSUE_TTL, false, || {
            Ok(json!({
                "number":4, "url":"https://github.com/o/r/issues/4","comments":[comment],
                "comments_omitted":0,"pr_references_truncated":false,
                "closed_unmerged_prs":[], "merged_prs":[], "cross_referenced_prs":[]
            }))
        })
        .unwrap();
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issue(&target)
    .unwrap();
    assert_eq!(out["issue"]["comments"][0], comment);
    assert_eq!(out["issue"]["maintainer_opinions"]["complete"], false);
    assert_eq!(out["issue"]["maintainer_opinions"]["entries"], json!([]));
    assert_eq!(api.calls.get(), 0);
}

#[test]
fn evidence_history_cap_preserves_unread_prs() {
    let mut store = store("history-cap");
    let api = FakeApi::default();
    let mut response = maaend_issue(7138, 7334, true);
    let nodes: Vec<_> = (7334..7341)
        .map(|n| {
            json!({
                "number":n,"url":format!("https://github.com/MaaEnd/MaaEnd/pull/{n}"),
                "state":"CLOSED","repository":{"nameWithOwner":"MaaEnd/MaaEnd"}
            })
        })
        .collect();
    response["data"]["repository"]["issueOrPullRequest"]["allLinks"]["nodes"] = json!(nodes);
    api.graphql.borrow_mut().push(response);
    let message = format!("API rate limit exceeded {}", "界".repeat(300));
    for _ in 0..5 {
        api.graphql
            .borrow_mut()
            .push(json!({"errors":[{"message":message}]}));
    }
    let out = App {
        store: &mut store,
        api: &api,
        refresh: false,
    }
    .issue(&"maaend/maaend#7138".parse().unwrap())
    .unwrap();
    assert_eq!(api.calls.get(), 6);
    let prs = out["issue"]["closed_unmerged_prs"].as_array().unwrap();
    assert_eq!(prs.len(), 7);
    assert_eq!(prs[4]["history"]["unavailable"], "read_failed");
    let error = prs[4]["history"]["error"].as_str().unwrap();
    assert!(error.contains("API rate limit exceeded"));
    assert_eq!(error.chars().count(), 300);
    assert!(error.ends_with('…'));
    assert!(prs[5]["history"].get("error").is_none());
    assert_eq!(prs[5]["history"]["truncated"], true);
    assert_eq!(prs[6]["history"]["closure"]["status"], "unknown");
}

#[test]
fn evidence_malformed_comments_keep_the_issue_but_not_a_complete_snapshot() {
    let mut store = store("malformed-comments");
    let api = FakeApi::default();
    let mut good = maaend_issue(7138, 7334, true);
    let issue = &mut good["data"]["repository"]["issueOrPullRequest"];
    issue["allLinks"] = json!({"nodes":[]});
    issue["comments"]["totalCount"] = json!(1);
    issue["thread"] = json!({"nodes":[{"author":{"login":"lead","__typename":"User"},
        "authorAssociation":"OWNER","createdAt":"2026-01-02T00:00:00Z",
        "url":"https://github.com/MaaEnd/MaaEnd/issues/7138#issuecomment-1","body":"I support this feature."}]});
    let mut run = || {
        App {
            store: &mut store,
            api: &api,
            refresh: false,
        }
        .issue(&"maaend/maaend#7138".parse().unwrap())
        .unwrap()
    };
    for field in ["body", "authorAssociation", "author/__typename", "url"] {
        let mut bad = good.clone();
        *bad.pointer_mut(&format!(
            "/data/repository/issueOrPullRequest/thread/nodes/0/{field}"
        ))
        .unwrap() = Value::Null;
        api.graphql.borrow_mut().push(bad);
        let out = run();
        assert_eq!(out["issue"]["number"], 7138);
        assert_eq!(out["issue"]["comment_evidence_incomplete"], true, "{field}");
        assert_eq!(out["issue"]["maintainer_opinions"]["complete"], false);
        assert_eq!(out["issue"]["maintainer_opinions"]["entries"], json!([]));
    }
    api.graphql.borrow_mut().push(good);
    assert_eq!(
        run()["issue"]["maintainer_opinions"]["entries"][0]["stance"],
        "support"
    );
    assert_eq!(run()["meta"]["cached"], true);
    assert_eq!(api.calls.get(), 5);
}
