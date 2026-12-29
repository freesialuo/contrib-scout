//! Command logic, with `gh` replaced by canned output.

use super::*;
use std::cell::RefCell;

/// A fresh database path.
fn db_path(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "contrib-scout-app-{name}-{}-{next}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("state.db");
    let _ = std::fs::remove_file(&path);
    path
}

/// Parses as `main` does.
fn parse(argv: &[&str]) -> Result<Cli, clap::Error> {
    parse_cli(argv.iter().map(OsString::from).collect())
}

/// Runs a command line on the database at `path`, as agent `a`.
fn call(path: &std::path::Path, argv: &[&str]) -> Result<Value> {
    let mut all = vec!["cs", "--db", path.to_str().unwrap(), "--agent", "a"];
    all.extend(argv);
    let text = run(parse(&all).unwrap())?;
    Ok(serde_json::from_str(&text).unwrap())
}

/// The arguments after `search <kind>` as clap hands them over.
fn search_args(argv: &[&str]) -> (Kind, Vec<String>) {
    match parse(argv).unwrap().command {
        Command::Search { kind, args } => (kind, args),
        _ => panic!("not a search"),
    }
}

/// What `gh` is sent for a command line, when it answers with no results.
fn sent(argv: &[&str]) -> Vec<String> {
    let store = Store::open(&db_path("sent")).unwrap();
    let (kind, args) = search_args(argv);
    let sent = RefCell::new(Vec::new());
    search(&store, kind, &args, |args| {
        sent.replace(args.to_vec());
        Ok(b"[]".to_vec())
    })
    .unwrap();
    sent.into_inner()
}

#[test]
fn gh_gets_the_agents_arguments_and_the_fields_that_name_a_result() {
    // No --json: the columns gh shows by default, and url.
    assert_eq!(
        sent(&["cs", "search", "repos", "language:rust", "--limit", "5"]),
        [
            "search",
            "repos",
            "--json",
            "fullName,description,visibility,updatedAt,url",
            "language:rust",
            "--limit",
            "5"
        ]
    );
    assert_eq!(
        sent(&["cs", "search", "issues", "--repo", "o/r", "--no-assignee"]),
        [
            "search",
            "issues",
            "--json",
            "repository,number,state,title,labels,updatedAt,url",
            "--repo",
            "o/r",
            "--no-assignee"
        ]
    );
    // With --json, in either spelling: gh merges ours into the agent's.
    assert_eq!(
        sent(&["cs", "search", "repos", "--json", "stargazersCount", "cli"]),
        [
            "search",
            "repos",
            "--json",
            "fullName",
            "--json",
            "stargazersCount",
            "cli"
        ]
    );
    assert_eq!(
        sent(&[
            "cs",
            "search",
            "issues",
            "--json=title",
            "--jq",
            ".[0:1]",
            "x"
        ]),
        [
            "search",
            "issues",
            "--json",
            "repository,number",
            "--json=title",
            "--jq",
            ".[0:1]",
            "x"
        ]
    );
    // Flags gh may gain, or that it will refuse, are its own business.
    assert_eq!(
        sent(&["cs", "search", "issues", "--new-flag=1", "-L", "3"])[4..],
        ["--new-flag=1", "-L", "3"]
    );
}

#[test]
fn hide_marked_is_ours_wherever_it_stands_before_a_double_dash() {
    let fields = "repository,number,state,title,labels,updatedAt,url";
    for argv in [
        &[
            "cs",
            "search",
            "issues",
            "--hide-marked",
            "--limit",
            "5",
            "q",
        ][..],
        &[
            "cs",
            "search",
            "issues",
            "--limit",
            "5",
            "--hide-marked",
            "q",
        ],
        &[
            "cs",
            "search",
            "issues",
            "--limit",
            "5",
            "q",
            "--hide-marked",
        ],
        &[
            "cs",
            "--agent",
            "a",
            "--db",
            "x.db",
            "search",
            "issues",
            "--limit",
            "5",
            "q",
            "--hide-marked",
        ],
    ] {
        assert_eq!(
            sent(argv),
            ["search", "issues", "--json", fields, "--limit", "5", "q"],
            "{argv:?}"
        );
    }
}

#[test]
fn only_unmarked_is_ours_too_with_or_without_hide_marked() {
    for argv in [
        &["cs", "search", "repos", "--only-unmarked", "q", "-L", "5"][..],
        &["cs", "search", "repos", "q", "-L", "5", "--only-unmarked"],
        &[
            "cs",
            "search",
            "repos",
            "--hide-marked",
            "q",
            "--only-unmarked",
            "-L",
            "5",
        ],
    ] {
        assert_eq!(sent(argv)[4..], ["q", "-L", "5"], "{argv:?}");
    }
}

#[test]
fn the_agents_double_dash_reaches_gh() {
    let fields = "repository,number,state,title,labels,updatedAt,url";
    // First, in the middle, and with negative words behind it.
    assert_eq!(
        sent(&["cs", "search", "issues", "--", "-label:bug"]),
        ["search", "issues", "--json", fields, "--", "-label:bug"]
    );
    assert_eq!(
        sent(&[
            "cs",
            "search",
            "issues",
            "--limit",
            "1",
            "--hide-marked",
            "--",
            "repo:o/r",
            "is:open",
            "-label:bug",
            "-is:pr"
        ]),
        [
            "search",
            "issues",
            "--json",
            fields,
            "--limit",
            "1",
            "--",
            "repo:o/r",
            "is:open",
            "-label:bug",
            "-is:pr"
        ]
    );
    // --agent and --db are still read between `search` and the kind.
    assert_eq!(
        sent(&["cs", "search", "--agent", "a", "issues", "--", "-label:bug"]),
        ["search", "issues", "--json", fields, "--", "-label:bug"]
    );
    // Behind it everything is a query word, gh's flags included.
    assert_eq!(
        sent(&["cs", "search", "issues", "--", "--json", "--help", "--"]),
        ["search", "issues", "--json", fields, "--", "--json", "--help", "--"]
    );
}

#[test]
fn search_help_is_our_own_and_opens_nothing() {
    // A database that cannot be opened: its path is a directory.
    let dir = db_path("help").parent().unwrap().to_owned();
    let dir = dir.to_str().unwrap();
    for argv in [
        &["cs", "--db", dir, "search", "issues", "--help"][..],
        &[
            "cs", "--db", dir, "search", "repos", "--limit", "5", "-h", "q",
        ],
    ] {
        let help = run(parse(argv).unwrap()).unwrap();
        assert!(help.contains("--hide-marked"), "{help}");
        assert!(help.contains("--only-unmarked"), "{help}");
        assert!(help.contains("gh search"), "{help}");
    }
    assert!(run(parse(&["cs", "--db", dir, "tags"]).unwrap()).is_err());
    let kind = parse(&["cs", "search", "--help"]).err().unwrap().kind();
    assert_eq!(kind, ErrorKind::DisplayHelp);
}

/// A search for the word `q`.
fn q() -> Vec<String> {
    vec!["q".to_owned()]
}

/// `gh search issues` output for issues of `o/r` and `x/y`.
fn issues(numbers: &[(&str, u64)]) -> Vec<u8> {
    let results: Vec<Value> = numbers
        .iter()
        .map(|(repo, number)| {
            json!({"number": number, "repository": {"name": "r", "nameWithOwner": repo},
                   "title": format!("issue {number}"), "updatedAt": "2026-01-01T00:00:00Z"})
        })
        .collect();
    serde_json::to_vec(&results).unwrap()
}

#[test]
fn results_keep_gh_order_and_fields_and_get_their_marks() {
    let path = db_path("annotate");
    call(
        &path,
        &["mark", "O/R#2", "--status", "wip", "--tag", "issue:docs"],
    )
    .unwrap();
    call(
        &path,
        &["mark", "o/r", "--status", "info", "--note", "AI: disclose"],
    )
    .unwrap();
    let store = Store::open(&path).unwrap();
    let printed = issues(&[("O/R", 3), ("x/y", 2), ("o/r", 2)]);
    let (results, hidden) = search(&store, Kind::Issues, &q(), |_| Ok(printed.clone())).unwrap();
    assert_eq!(hidden, 0);
    let asked: Vec<Value> = serde_json::from_slice(&printed).unwrap();
    assert_eq!(results.len(), 3);
    for (result, asked) in results.iter().zip(&asked) {
        // Everything gh printed, and two fields more.
        let mut result = result.as_object().unwrap().clone();
        assert!(result.remove("mark").is_some());
        assert!(result.remove("repo_mark").is_some());
        assert_eq!(&Value::Object(result), asked);
    }
    assert_eq!(results[0]["mark"], Value::Null);
    assert_eq!(results[0]["repo_mark"]["note"], "AI: disclose");
    assert_eq!(results[1]["mark"], Value::Null);
    assert_eq!(results[1]["repo_mark"], Value::Null);
    let mark = &results[2]["mark"];
    assert_eq!(mark["target"], "o/r#2");
    assert_eq!(mark["status"], "wip");
    assert_eq!(mark["agent"], "a");
    assert_eq!(mark["tags"], json!(["issue:docs"]));
    assert!(mark["marked_at"].is_string());

    // A repository has one mark, its own.
    let printed = br#"[{"fullName":"x/y","url":"u"},{"fullName":"O/R","url":"v"}]"#;
    let (results, _) = search(&store, Kind::Repos, &q(), |_| Ok(printed.to_vec())).unwrap();
    assert_eq!(
        results[0],
        json!({"fullName": "x/y", "url": "u", "mark": null})
    );
    assert_eq!(results[1]["mark"]["status"], "info");
    assert_eq!(results[1].get("repo_mark"), None);
}

#[test]
fn annotate_refreshes_repeated_issues_from_one_snapshot() {
    let path = wal_db("annotate-snapshot");
    call(&path, &["mark", "o/r", "--status", "info", "--note", "old"]).unwrap();
    let store = Store::open(&path).unwrap();
    let repo = "O/R".parse().unwrap();
    let input = r#"[
        {"number":1,"mark":"stale","repo_mark":null},
        {"number":1,"url":"https://github.com/o/r/issues/1","labels":["bug"]}
    ]"#;
    write_after_first_read(&path, &["mark", "o/r", "o/r#1", "--status", "wip"]);
    let rows = annotate_issues(&store, input, Some(&repo)).unwrap();
    let rows = serde_json::to_value(rows).unwrap();
    assert_eq!(rows[0]["repo_mark"]["note"], "old");
    assert_eq!(rows[1]["repo_mark"], rows[0]["repo_mark"]);
    assert_eq!(rows[0]["mark"], Value::Null);
    assert_eq!(rows[1]["mark"], Value::Null);
    assert_eq!(rows[1]["labels"], json!(["bug"]));
    let saved = serde_json::to_string(&rows).unwrap();
    for row in annotate_issues(&store, &saved, Some(&repo)).unwrap() {
        let row = serde_json::to_value(row).unwrap();
        assert_eq!(row["repo_mark"]["status"], "wip");
        assert_eq!(row["mark"]["target"], "o/r#1");
    }
}

#[test]
fn annotate_checks_mixed_repository_identities() {
    let path = db_path("annotate-mixed-names");
    call(&path, &["mark", "o/r#12", "--status", "wip"]).unwrap();
    let store = Store::open(&path).unwrap();
    let repo = "o/r".parse().unwrap();
    let good = json!({
        "nameWithOwner": "O/r", "full_name": "o/R", "fullName": "O/R",
        "name": "R", "owner": {"login": "O", "id": 1}, "html_url": "https://github.com/o/R"
    });
    for command_repo in [None, Some(&repo)] {
        let first = json!({"number": 12, "repository": good});
        let rows = annotate_issues(&store, &json!([first]).to_string(), command_repo).unwrap();
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows[0]["mark"]["target"], "o/r#12");
        assert_eq!(rows[0]["repository"], good);

        for (field, conflict) in [
            ("full_name", json!("x/y")),
            ("fullName", json!("x/y")),
            ("name", json!("y")),
            ("owner", json!({"login": "x"})),
            ("owner", json!("x")),
            ("owner", json!({"id": 1})),
            ("html_url", json!("https://github.com/x/y")),
        ] {
            let mut second = first.clone();
            second["repository"][field] = conflict;
            let input = json!([first, second]).to_string();
            let error = annotate_issues(&store, &input, command_repo).unwrap_err();
            assert_eq!(error.to_string(), "row 2");
            assert!(format!("{error:#}").contains(&format!("repository.{field}")));
        }
    }
}

#[test]
fn annotate_uses_the_command_repository_when_only_metadata_is_present() {
    let path = db_path("annotate-metadata");
    call(&path, &["mark", "o/r#1", "--status", "wip"]).unwrap();
    let store = Store::open(&path).unwrap();
    let repo = "o/r".parse().unwrap();
    for metadata in [
        json!({}),
        json!({"description": "project"}),
        json!({"url": "https://github.com/O/R"}),
        json!({"url": "https://github.com/O/R", "description": "project"}),
    ] {
        let input = json!([{"number": 1, "repository": metadata}]).to_string();
        let rows = annotate_issues(&store, &input, Some(&repo)).unwrap();
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows[0]["mark"]["target"], "o/r#1");
        assert_eq!(rows[0]["repository"], metadata);
        let error = annotate_issues(&store, &input, None).unwrap_err();
        assert_eq!(error.to_string(), "row 1");
    }
}

#[test]
fn annotate_checks_every_identity_even_with_a_repository() {
    let store = Store::open(&db_path("annotate-invalid")).unwrap();
    let repo = "o/r".parse().unwrap();
    let first = json!({"number": 2, "repository": {"nameWithOwner": "o/r", "name": "r"}});
    for bad in [
        json!(null),
        json!([]),
        json!({}),
        json!({"number": "1"}),
        json!({"number": 1.5}),
        json!({"number": 0}),
        json!({"number": -1}),
        json!({"number": i64::MAX as u64 + 1}),
        json!({"number": 1, "repository": null}),
        json!({"number": 1, "repository": {"nameWithOwner": null}}),
        json!({"number": 1, "repository": {"name": "y", "owner": {"login": "x"}}}),
        json!({"number": 1, "repository": {"name": "y", "url": "https://github.com/o/r"}}),
        json!({"number": 1, "repository": {"owner": {"login": "x"}}}),
        json!({"number": 1, "repository": {"full_name": "x/y"}}),
        json!({"number": 1, "repository": {"fullName": "x/y"}}),
        json!({"number": 1, "repository": {"html_url": "https://github.com/x/y"}}),
        json!({"number": 1, "repository": {"url": "https://github.com/x/y"}}),
        json!({"number": 1, "repository": {"url": "https://ghe.example/o/r"}}),
        json!({"number": 1, "repository": {"nameWithOwner": "bad"}}),
        json!({"number": 1, "repository": {"nameWithOwner": "x/y"}}),
        json!({"number": 1, "repository": {"nameWithOwner": "https://o/r"}}),
        json!({"number": 1, "repository": {"nameWithOwner": "o/r", "url": "https://ghe.example/o/r"}}),
        json!({"number": 1, "repository": {"nameWithOwner": "o/r", "url": "https://github.com/x/y"}}),
        json!({"number": 1, "url": "https://github.com.example/o/r/issues/1"}),
        json!({"number": 1, "url": "https://github.com/x/y/issues/1"}),
        json!({"number": 1, "url": "https://github.com/o/r/issues/2"}),
    ] {
        let input = json!([first, bad]).to_string();
        let error = annotate_issues(&store, &input, Some(&repo)).unwrap_err();
        assert_eq!(error.to_string(), "row 2", "{input}: {error:#}");
    }
}

#[test]
fn annotate_checks_the_issue_url_path_independently_of_its_fragment() {
    let path = db_path("annotate-issue-url");
    call(&path, &["mark", "o/r#12", "--status", "wip"]).unwrap();
    let store = Store::open(&path).unwrap();
    let repo = "o/r".parse().unwrap();
    let mut input = json!([
        {"number": 12, "url": "https://github.com/O/R/issues/12#issuecomment-123"},
        {"number": 12, "url": "https://github.com/o/r/pull/12?tab=conversation#top",
         "html_url": "https://github.com/o/r/pull/12#discussion"},
        {"number": 12, "html_url": "https://github.com/o/r/issues/12"}
    ]);

    let rows = annotate_issues(&store, &input.to_string(), Some(&repo)).unwrap();
    for row in rows {
        assert_eq!(
            serde_json::to_value(row).unwrap()["mark"]["target"],
            "o/r#12"
        );
    }

    for wrong_link in [
        "https://github.com/x/y/issues/12",
        "https://github.com/o/r/issues/78",
    ] {
        input[1]["html_url"] = json!(wrong_link);
        let error = annotate_issues(&store, &input.to_string(), Some(&repo)).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "row 2: html_url does not match o/r#12"
        );
    }
    input[1].as_object_mut().unwrap().remove("html_url");
    input[1]["url"] = json!("https://github.com/o/r#12");
    let error = annotate_issues(&store, &input.to_string(), Some(&repo)).unwrap_err();
    assert_eq!(format!("{error:#}"), "row 2: url does not match o/r#12");

    for suffix in ["?source=https://github.com/", "#https://github.com/"] {
        input[1]["url"] = json!(format!("o/r/issues/12{suffix}"));
        let error = annotate_issues(&store, &input.to_string(), Some(&repo)).unwrap_err();
        assert_eq!(format!("{error:#}"), "row 2: expected a github.com URL");
    }
}

#[test]
fn search_uses_one_snapshot_for_repeated_repositories() {
    let path = wal_db("search-snapshot");
    call(&path, &["mark", "o/r", "--status", "info", "--note", "old"]).unwrap();
    let store = Store::open(&path).unwrap();
    let printed = issues(&[("O/R", 3), ("x/y", 2), ("o/r", 1)]);
    let hide = ["q".to_owned(), "--hide-marked".to_owned()];
    let lookup = || search(&store, Kind::Issues, &hide, |_| Ok(printed.clone())).unwrap();

    // The repository switches to skip between its first and second appearances.
    write_after_first_read(
        &path,
        &["mark", "o/r", "o/r#1", "--status", "skip", "--note", "new"],
    );
    let (rows, hidden) = lookup();
    assert_eq!(hidden, 0);
    let numbers: Vec<_> = rows.iter().map(|r| r["number"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [3, 2, 1]);
    assert_eq!(rows[2]["mark"], Value::Null);
    assert_eq!(rows[0]["repo_mark"]["note"], "old");
    assert_eq!(rows[2]["repo_mark"], rows[0]["repo_mark"]);

    let (rows, hidden) = lookup();
    assert_eq!((rows.len(), hidden), (1, 2));
    assert_eq!(rows[0]["number"], 2);
}

#[test]
fn hide_marked_leaves_out_skip_and_nothing_else() {
    let path = db_path("hide");
    for (target, status) in [
        ("o/r#1", "skip"),
        ("o/r#2", "wip"),
        ("o/r#3", "info"),
        ("o/r#4", "shortlist"),
        ("x/y", "skip"),
    ] {
        call(&path, &["mark", target, "--status", status, "--note", "n"]).unwrap();
    }
    let store = Store::open(&path).unwrap();
    let printed = issues(&[
        ("o/r", 1),
        ("o/r", 2),
        ("o/r", 3),
        ("o/r", 4),
        ("o/r", 5),
        ("x/y", 9),
    ]);
    let numbers = |args: &[&str]| {
        let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        args.insert(0, "q".to_owned());
        let (results, hidden) =
            search(&store, Kind::Issues, &args, |_| Ok(printed.clone())).unwrap();
        let numbers: Vec<u64> = results
            .iter()
            .map(|r| r["number"].as_u64().unwrap())
            .collect();
        (numbers, hidden)
    };
    assert_eq!(numbers(&[]), (vec![1, 2, 3, 4, 5, 9], 0));
    // A skipped issue, and every issue of a skipped repository.
    assert_eq!(numbers(&["--hide-marked"]), (vec![2, 3, 4, 5], 2));

    let printed = br#"[{"fullName":"x/y"},{"fullName":"o/r"}]"#;
    let hide = ["q".to_owned(), "--hide-marked".to_owned()];
    let (results, hidden) = search(&store, Kind::Repos, &hide, |_| Ok(printed.to_vec())).unwrap();
    assert_eq!((results.len(), hidden), (1, 1));
    assert_eq!(results[0]["fullName"], "o/r");
}

#[test]
fn only_unmarked_leaves_out_every_result_with_a_mark_of_its_own() {
    let path = db_path("only-unmarked");
    // Each status on a repository with an unmarked issue, #5, and on an issue
    // of o/none, which has no mark.
    let statuses = ["skip", "info", "shortlist", "wip"];
    for (n, status) in (1..).zip(statuses) {
        let (repo, issue) = (format!("o/{status}"), format!("o/none#{n}"));
        let mark = ["mark", &repo, &issue, "--status", status, "--note", status];
        call(&path, &mark).unwrap();
    }
    let store = Store::open(&path).unwrap();
    let find = |kind, printed: &[u8], flags: &[&str]| {
        let mut args = q();
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        search(&store, kind, &args, |_| Ok(printed.to_vec())).unwrap()
    };

    let printed = issues(&[
        ("o/wip", 5),
        ("o/none", 1),
        ("o/skip", 5),
        ("o/none", 2),
        ("o/none", 5),
        ("o/info", 5),
        ("o/none", 3),
        ("o/none", 4),
        ("o/shortlist", 5),
    ]);
    let (results, hidden) = find(Kind::Issues, &printed, &["--only-unmarked"]);
    let kept: Vec<_> = results
        .iter()
        .map(|r| (&r["repository"]["nameWithOwner"], &r["repo_mark"]["note"]))
        .collect();
    // In the order of gh, and with the mark of the repository.
    assert_eq!(
        json!(kept),
        json!([
            ["o/wip", "wip"],
            ["o/none", null],
            ["o/info", "info"],
            ["o/shortlist", "shortlist"]
        ])
    );
    assert_eq!(hidden, 5);
    // The same as filtering what --hide-marked leaves, which it includes.
    let (mut piped, _) = find(Kind::Issues, &printed, &["--hide-marked"]);
    piped.retain(|result| result["mark"].is_null());
    assert_eq!(results, piped);
    let both = find(
        Kind::Issues,
        &printed,
        &["--only-unmarked", "--hide-marked"],
    );
    assert_eq!(both, (results, hidden));

    let printed = br#"[{"fullName":"o/wip"},{"fullName":"o/none"},{"fullName":"o/info"},
        {"fullName":"o/new"},{"fullName":"o/shortlist"},{"fullName":"o/skip"}]"#;
    let (results, hidden) = find(Kind::Repos, printed, &["--only-unmarked"]);
    assert_eq!(
        json!(results),
        json!([{"fullName": "o/none", "mark": null}, {"fullName": "o/new", "mark": null}])
    );
    assert_eq!(hidden, 4);
}

#[test]
fn output_that_is_not_a_list_of_results_is_an_error() {
    let store = Store::open(&db_path("reshaped")).unwrap();
    for (kind, printed) in [
        // --jq '.[].number', --jq length, --template, an object, nothing.
        (Kind::Issues, "4361\n4360\n"),
        (Kind::Issues, "2"),
        (Kind::Issues, "#1 a title\n"),
        (Kind::Issues, r#"{"number":1}"#),
        (Kind::Issues, ""),
        (Kind::Issues, "[1, 2]"),
        (Kind::Issues, r#"["o/r"]"#),
        // Results that lost a field that names them.
        (Kind::Issues, r#"[{"number":1}]"#),
        (Kind::Issues, r#"[{"repository":{"nameWithOwner":"o/r"}}]"#),
        (
            Kind::Issues,
            r#"[{"repository":{"nameWithOwner":"o/r"},"number":1},{"number":2}]"#,
        ),
        (Kind::Repos, r#"[{"name":"r"}]"#),
        (Kind::Repos, r#"[{"fullName":"not a repository"}]"#),
    ] {
        let error = search(&store, kind, &q(), |_| Ok(printed.as_bytes().to_vec())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("pipe the output of contrib-scout"),
            "{printed}: {error}"
        );
    }
    // No result, and a slice of the results, are lists.
    for printed in ["[]", r#"[{"fullName":"o/r"}]"#] {
        assert!(search(&store, Kind::Repos, &q(), |_| Ok(printed
            .as_bytes()
            .to_vec()))
        .is_ok());
    }
    // What cannot work is refused with what to do instead, and not sent.
    for (args, hint) in [
        (
            &["q", "--", "--hide-marked"][..],
            "--hide-marked goes before `--`",
        ),
        (
            &["q", "--", "--only-unmarked"],
            "--only-unmarked goes before `--`",
        ),
        (&["q", "--web"], "gh search repos ... --web"),
        (&["-w", "q"], "gh search repos ... --web"),
    ] {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let error = search(&store, Kind::Repos, &args, |_| panic!("sent")).unwrap_err();
        assert!(error.to_string().contains(hint), "{error}");
    }
    // Behind `--`, `--web` is a word like any other.
    let args = ["--".to_owned(), "--web".to_owned()];
    assert!(search(&store, Kind::Repos, &args, |_| Ok(b"[]".to_vec())).is_ok());
    // A search for nothing is refused as gh refuses it, and not sent.
    for args in [
        &[][..],
        &["--hide-marked".to_owned()],
        &["--only-unmarked".to_owned()],
    ] {
        let error = search(&store, Kind::Repos, args, |_| panic!("sent")).unwrap_err();
        assert_eq!(error.to_string(), "specify search keywords or flags");
    }
    // What gh says went wrong is passed on.
    let error = search(&store, Kind::Repos, &q(), |_| bail!("HTTP 403: slow down")).unwrap_err();
    assert_eq!(error.to_string(), "HTTP 403: slow down");
}

#[test]
fn skip_and_info_need_a_note() {
    let path = db_path("note");
    for (status, note) in [("skip", "  "), ("skip", "a\nb"), ("info", "")] {
        let argv = ["mark", "o/r", "--status", status, "--note", note];
        assert!(call(&path, &argv).is_err(), "{status} {note:?}");
    }
    let argv = [
        "mark",
        "o/r",
        "--status",
        "wip",
        "--tag",
        "AI:Banned",
        "--tag",
        "ai:banned",
    ];
    let out = call(&path, &argv).unwrap();
    assert_eq!(out["marked"], json!(["o/r"]));
    assert_eq!(out["tags"], json!(["ai:banned"]));
    assert_eq!(out["replaced"], json!([]));
    assert!(call(&path, &["mark", "o/r", "--status", "wip", "--tag", "a b"]).is_err());
}

#[test]
fn mark_file_writes_each_entry_and_reports_what_it_replaced() {
    let path = db_path("mark-file");
    let file = path.with_file_name("marks.json");
    let out = call(&path, &["mark", "O/R", "o/r", "--status", "wip"]).unwrap();
    assert_eq!(
        out,
        json!({
            "marked": ["o/r"], "status": "wip", "note": "", "tags": [],
            "agent": "a", "replaced": []
        })
    );
    let before = call(&path, &["marks"]).unwrap();
    std::fs::write(
        &file,
        r#"[
        {"target":"O/R#2","status":"info","note":"  已有 PR  ","tags":["Z","a","z"]},
        {"target":"github.com/O/R","status":"shortlist","note":"check tests","tags":["tests"]},
        {"target":"o/r#1","status":"wip"}
    ]"#,
    )
    .unwrap();
    let out = call(&path, &["mark", "--file", file.to_str().unwrap()]).unwrap();
    assert_eq!(out["marked"], json!(["o/r#2", "o/r", "o/r#1"]));
    assert_eq!(out["agent"], "a");
    assert_eq!(out["replaced"], before["marks"]);
    let after = call(&path, &["marks"]).unwrap();
    let time = &after["marks"][0]["marked_at"];
    assert!(time.is_string());
    assert_eq!(
        after["marks"],
        json!([
            {"target":"o/r","status":"shortlist","note":"check tests","tags":["tests"],"agent":"a","marked_at":time},
            {"target":"o/r#1","status":"wip","note":"","tags":[],"agent":"a","marked_at":time},
            {"target":"o/r#2","status":"info","note":"已有 PR","tags":["a","z"],"agent":"a","marked_at":time}
        ])
    );
}

#[test]
fn mark_file_writes_entries_whose_expected_marks_are_still_there() {
    let path = db_path("file-unchanged");
    let file = path.with_file_name("marks.json");
    let old = ["mark", "o/r#1", "o/r#2", "--status", "shortlist"];
    call(&path, &old).unwrap();
    let before = call(&path, &["marks"]).unwrap()["marks"].clone();
    // One entry has nothing to expect, and is written as before.
    let entries = json!([
        {"target":"O/R#2","status":"info","note":"taken","tags":["x"],"if_unchanged":before[1]},
        {"target":"o/r","status":"wip"},
        {"target":"o/r#1","status":"wip","if_unchanged":before[0]}
    ]);
    std::fs::write(&file, entries.to_string()).unwrap();
    let out = call(&path, &["mark", "--file", file.to_str().unwrap()]).unwrap();
    assert_eq!(
        out,
        json!({
            "marked": ["o/r#2", "o/r", "o/r#1"], "agent": "a",
            "replaced": [before[1], before[0]]
        })
    );
    let after = call(&path, &["marks", "o/r#2"]).unwrap()["marks"][0].clone();
    assert_eq!(
        (&after["status"], &after["note"], &after["tags"]),
        (&json!("info"), &json!("taken"), &json!(["x"]))
    );
}

#[test]
fn mark_file_can_keep_replace_and_start_marks_together() {
    let path = db_path("file-keep");
    let file = path.with_file_name("marks.json");
    let args = ["mark", "--file", file.to_str().unwrap()];
    let initial = json!([
        {"target":"o/r#1","status":"shortlist","note":"看 \"tests\"","tags":["offline","rust"]},
        {"target":"o/r#2","status":"wip","note":"review","tags":["docs"]},
        {"target":"o/r#3","status":"shortlist","note":"old","tags":["old"]}
    ]);
    std::fs::write(&file, initial.to_string()).unwrap();
    call(&path, &args).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE marks SET agent = 'scout', marked_at = 1000", [])
        .unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let entries = json!([
        {"target":"o/r#1","status":"info","keep_details":true,"if_unchanged":before["marks"][0],"if_unmarked":false},
        {"target":"o/r#2","status":"shortlist","keep_details":true},
        {"target":"o/r#3","status":"skip","keep_details":false,"note":"taken","if_unmarked":false},
        {"target":"o/r#4","status":"wip","keep_details":true,"if_unmarked":true},
        {"target":"o/r#5","status":"shortlist","keep_details":true,"if_unmarked":true}
    ]);
    std::fs::write(&file, entries.to_string()).unwrap();
    let out = call(
        &path,
        &["mark", "--file", file.to_str().unwrap(), "--with-written"],
    )
    .unwrap();
    assert_eq!(out["replaced"], before["marks"]);
    let after = call(&path, &["marks"]).unwrap();
    assert_eq!(out["written"], after["marks"]);
    let time = &after["marks"][0]["marked_at"];
    assert_ne!(time, &before["marks"][0]["marked_at"]);
    assert_eq!(
        after["marks"],
        json!([
            {"target":"o/r#1","status":"info","note":"看 \"tests\"","tags":["offline","rust"],"agent":"a","marked_at":time},
            {"target":"o/r#2","status":"shortlist","note":"review","tags":["docs"],"agent":"a","marked_at":time},
            {"target":"o/r#3","status":"skip","note":"taken","tags":[],"agent":"a","marked_at":time},
            {"target":"o/r#4","status":"wip","note":"","tags":[],"agent":"a","marked_at":time},
            {"target":"o/r#5","status":"shortlist","note":"","tags":[],"agent":"a","marked_at":time}
        ])
    );
}

#[test]
fn mark_file_rolls_back_when_kept_details_need_a_note() {
    let path = db_path("file-keep-note");
    let file = path.with_file_name("marks.json");
    call(&path, &["mark", "o/r#1", "--status", "wip"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    for target in ["o/r#1", "o/r#2"] {
        for status in ["skip", "info"] {
            let entries = json!([
                {"target":"o/r","status":"shortlist","if_unmarked":true},
                {"target":target,"status":status,"keep_details":true}
            ]);
            std::fs::write(&file, entries.to_string()).unwrap();
            let error = call(&path, &["mark", "--file", file.to_str().unwrap()]).unwrap_err();
            let message = format!("{error:#}");
            let preview = call(
                &path,
                &["mark", "--file", file.to_str().unwrap(), "--dry-run"],
            )
            .unwrap_err();
            assert_eq!(format!("{preview:#}"), message);
            assert!(
                message.contains(&format!("entry 2 ({target})")) && message.contains("note"),
                "{message}"
            );
            assert_eq!(call(&path, &["marks"]).unwrap(), before);
        }
    }
}

#[test]
fn mark_file_names_the_bad_entry_and_leaves_the_board_alone() {
    let path = db_path("bad-entry");
    let file = path.with_file_name("marks.json");
    call(&path, &["mark", "o/r#2", "--status", "wip"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let args = ["mark", "--file", file.to_str().unwrap()];
    let expecting = |mark: Value| json!({"target":"o/r","status":"wip","if_unchanged":mark});
    let mut contradictory = expecting(before["marks"][0].clone());
    contradictory["if_unchanged"]["target"] = json!("o/r");
    contradictory["if_unmarked"] = json!(true);
    for (bad, reason) in [
        (json!({"target":"o/r","status":"info"}), "note"),
        (json!({"target":"o/r","status":"skip","note":"  "}), "note"),
        (
            json!({"target":"o/r","status":"wip","note":"a\nb"}),
            "one line",
        ),
        (
            json!({"target":"o/r","status":"info","note":"x\u{2029}y"}),
            "one line",
        ),
        (json!({"target":"o/r#0","status":"wip"}), "issue number"),
        (
            json!({"target":"https://github.com/O/R/pull/2","status":"wip"}),
            "duplicate",
        ),
        (json!({"target":"o/r","status":"done"}), "status"),
        (
            json!({"target":"o/r","status":"wip","tags":["a b"]}),
            "bad tag",
        ),
        (json!({"target":"o/r","status":"wip","tags":[42]}), "string"),
        (json!({"target":"o/r","status":"wip","note":null}), "string"),
        (
            json!({"target":"o/r","status":"wip","tags":null}),
            "sequence",
        ),
        (
            json!({"target":"o/r","status":"wip","keep_details":true,"note":""}),
            "keep_details",
        ),
        (
            json!({"target":"o/r","status":"wip","keep_details":true,"tags":[]}),
            "keep_details",
        ),
        (
            json!({"target":"o/r","status":"wip","keep_details":null}),
            "bool",
        ),
        (
            json!({"target":"o/r","status":"wip","keep_details":"true"}),
            "bool",
        ),
        (
            json!({"target":"o/r","status":"wip","if_unmarked":null}),
            "bool",
        ),
        (
            json!({"target":"o/r","status":"wip","if_unmarked":1}),
            "bool",
        ),
        (contradictory, "if_unmarked"),
        (json!({"target":"o/r"}), "status"),
        (json!({"status":"wip"}), "target"),
        (json!({"target":"o/r","status":"wip","tag":["x"]}), "tag"),
        (json!(["o/r", "wip", "", []]), "object"),
        // What `.marks[0]` gives for an unmarked target is not a missing field.
        (expecting(Value::Null), "if_unchanged expects a JSON mark"),
        (expecting(json!([])), "if_unchanged expects a JSON mark"),
        (expecting(json!({"target":"o/r"})), "invalid if_unchanged"),
        (
            expecting(before["marks"][0].clone()),
            "if_unchanged expects the mark for o/r",
        ),
        (
            json!({"target":"o/r","status":"wip","if_unchaged":before["marks"][0]}),
            "unknown field",
        ),
    ] {
        let entries = json!([{"target":"o/r#2","status":"shortlist"}, bad]);
        std::fs::write(&file, entries.to_string()).unwrap();
        let error = format!("{:#}", call(&path, &args).unwrap_err());
        let preview = call(
            &path,
            &["mark", "--file", file.to_str().unwrap(), "--dry-run"],
        )
        .unwrap_err();
        assert_eq!(format!("{preview:#}"), error);
        assert!(
            error.contains("entry 2") && error.contains(reason),
            "{error}"
        );
        assert_eq!(call(&path, &["marks"]).unwrap(), before);
    }
    std::fs::write(
        &file,
        r#"[{"target":"o/r","status":"wip","status":"info"}]"#,
    )
    .unwrap();
    let error = format!("{:#}", call(&path, &args).unwrap_err());
    assert!(
        error.contains("entry 1") && error.contains("duplicate field"),
        "{error}"
    );
    for bytes in [&b"{}"[..], b"[]", b"[", b"[\xff]"] {
        std::fs::write(&file, bytes).unwrap();
        assert!(call(&path, &args).is_err());
        assert_eq!(call(&path, &["marks"]).unwrap(), before);
    }
}

#[test]
fn silently_skipped_writes_roll_back_the_whole_batch() {
    let path = db_path("skipped-writes");
    call(&path, &["mark", "o/r#1", "o/r#2", "--status", "shortlist"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let saved = path.with_file_name("saved.json");
    std::fs::write(&saved, before["marks"].to_string()).unwrap();
    let batch = path.with_file_name("batch.json");
    std::fs::write(
        &batch,
        r#"[{"target":"o/r#1","status":"wip"},{"target":"o/r#2","status":"wip"}]"#,
    )
    .unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER skip_insert BEFORE INSERT ON marks WHEN NEW.number = 2
             BEGIN SELECT RAISE(IGNORE); END;
             CREATE TRIGGER skip_delete BEFORE DELETE ON marks WHEN OLD.number = 2
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();

    for args in [
        &["mark", "o/r#1", "o/r#2", "--status", "wip"][..],
        &["mark", "--file", batch.to_str().unwrap(), "--with-written"],
        &["unmark", "o/r#1", "o/r#2"],
        &["unmark", "--file", saved.to_str().unwrap()],
    ] {
        let error = call(&path, args).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("0 rows"), "{message}");
        if args[1] == "--file" {
            assert!(message.contains("entry 2 (o/r#2)"), "{message}");
        }
        assert_eq!(call(&path, &["marks"]).unwrap(), before);
    }
    assert_eq!(
        call(&path, &["unmark", "o/r#3"]).unwrap(),
        json!({"removed":[]})
    );
}

#[test]
fn mark_file_rolls_back_a_database_error_after_a_replacement() {
    let path = db_path("rollback");
    let file = path.with_file_name("marks.json");
    call(&path, &["mark", "o/r", "--status", "wip"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_second BEFORE INSERT ON marks
             WHEN NEW.number = 2 AND (SELECT status FROM marks WHERE number = 0) = 'shortlist'
             BEGIN SELECT RAISE(ABORT, 'second insert failed'); END;",
        )
        .unwrap();
    std::fs::write(
        &file,
        r#"[
        {"target":"o/r","status":"shortlist"},
        {"target":"o/r#2","status":"wip"}
    ]"#,
    )
    .unwrap();
    call(
        &path,
        &["mark", "--file", file.to_str().unwrap(), "--dry-run"],
    )
    .unwrap();
    let error = call(
        &path,
        &["mark", "--file", file.to_str().unwrap(), "--with-written"],
    )
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("entry 2 (o/r#2)") && message.contains("second insert failed"),
        "{message}"
    );
    assert_eq!(call(&path, &["marks"]).unwrap(), before);
}

#[test]
fn dry_run_shows_what_will_be_cleared_kept_or_added() {
    let path = db_path("preview");
    let file = path.with_file_name("marks.json");
    call(
        &path,
        &[
            "mark", "o/r#1", "o/r#2", "o/r#3", "--status", "info", "--note", "old", "--tag", "old",
        ],
    )
    .unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let entries = json!([
        {"target":"https://github.com/O/R/issues/1","status":"wip","if_unchanged":before["marks"][0]},
        {"target":"o/r#2","status":"wip","note":"","tags":[]},
        {"target":"o/r#3","status":"skip","keep_details":true},
        {"target":"o/r#4","status":"info","note":"  你好  ","tags":["Z","a","z"],"if_unmarked":true}
    ]);
    std::fs::write(&file, entries.to_string()).unwrap();
    let out = call(
        &path,
        &["mark", "--file", file.to_str().unwrap(), "--dry-run"],
    )
    .unwrap();
    let empty = json!({"status":"wip","note":"","tags":[],"agent":"a"});
    assert_eq!(
        out,
        json!({"preview":[
            {"entry":1,"target":"o/r#1","previous":before["marks"][0],"proposed":empty},
            {"entry":2,"target":"o/r#2","previous":before["marks"][1],"proposed":empty},
            {"entry":3,"target":"o/r#3","previous":before["marks"][2],
             "proposed":{"status":"skip","note":"old","tags":["old"],"agent":"a"}},
            {"entry":4,"target":"o/r#4","previous":null,
             "proposed":{"status":"info","note":"你好","tags":["a","z"],"agent":"a"}}
        ]})
    );
    assert_eq!(call(&path, &["marks"]).unwrap(), before);
}

#[test]
fn dry_run_does_not_initialize_a_board() {
    let path = db_path("preview-empty");
    let file = path.with_file_name("marks.json");
    std::fs::write(
        &file,
        r#"[{"target":"o/r","status":"wip","if_unmarked":true}]"#,
    )
    .unwrap();
    let args = ["mark", "--file", file.to_str().unwrap(), "--dry-run"];
    let dir = path.with_file_name("missing");
    let preview = call(&dir.join("board.db"), &args).unwrap();
    assert!(preview["preview"][0]["previous"].is_null());
    assert!(!dir.exists());
    std::fs::write(&path, []).unwrap();
    assert_eq!(call(&path, &args).unwrap(), preview);
    assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
}

#[test]
fn dry_run_reads_the_whole_batch_in_one_snapshot() {
    let path = wal_db("preview-wal");
    let file = path.with_file_name("marks.json");
    call(&path, &["mark", "o/r#2", "--status", "wip"]).unwrap();
    let old = call(&path, &["marks"]).unwrap()["marks"][0].clone();
    let entries = json!([
        {"target":"o/r#1","status":"wip"},
        {"target":"o/r#2","status":"shortlist","if_unchanged":old}
    ]);
    std::fs::write(&file, entries.to_string()).unwrap();
    write_after_first_read(&path, &["unmark", "o/r#2"]);
    let out = call(
        &path,
        &["mark", "--file", file.to_str().unwrap(), "--dry-run"],
    )
    .unwrap();
    assert_eq!(out["preview"][1]["previous"], old);
    assert_eq!(call(&path, &["marks"]).unwrap()["total"], 0);
}

#[test]
fn written_follows_input_order_beyond_the_listing_limit() {
    let path = db_path("written");
    let file = path.with_file_name("marks.json");
    let entries: Vec<_> = (1..=106)
        .rev()
        .map(|n| {
            json!({
                "target":format!("https://github.com/O/R/issues/{n}"),
                "status":"info","note":"  你好  ","tags":["Z","a","z"]
            })
        })
        .collect();
    std::fs::write(&file, json!(entries).to_string()).unwrap();
    let out = call(
        &path,
        &["mark", "--file", file.to_str().unwrap(), "--with-written"],
    )
    .unwrap();
    let all = call(&path, &["marks", "--limit", "0"]).unwrap();
    let written = out["written"].as_array().unwrap();
    assert_eq!(written.len(), 106);
    for (i, mark) in written.iter().enumerate() {
        assert_eq!(mark, &all["marks"][105 - i]);
        assert_eq!(mark["target"], out["marked"][i]);
        assert_eq!(mark["note"], "你好");
        assert_eq!(mark["tags"], json!(["a", "z"]));
    }
}

#[test]
fn mark_batches_are_an_alternative_to_positional_marks() {
    for args in [
        &["cs", "mark", "o/r", "--status", "wip", "--dry-run"][..],
        &["cs", "mark", "--stdin", "--dry-run", "--with-written"],
        &[
            "cs",
            "mark",
            "--file",
            "batch",
            "--dry-run",
            "--with-written",
        ],
    ] {
        assert_eq!(
            parse(args).err().unwrap().kind(),
            ErrorKind::ArgumentConflict
        );
    }
    let args = ["cs", "mark", "--file", "marks.json", "--stdin"];
    assert_eq!(
        parse(&args).err().unwrap().kind(),
        ErrorKind::ArgumentConflict
    );
    for extra in [
        &["o/r"][..],
        &["--if-unchanged", "{}"],
        &["--if-unchanged", "-"],
        &["--if-unmarked"],
        &["--keep-details"],
        &["--status", "wip"],
        &["--note", ""],
        &["--tag", "x"],
        &["--add-tag", "x"],
        &["--remove-tag", "x"],
    ] {
        for source in [&["--file", "marks.json"][..], &["--stdin"]] {
            let args = [&["cs", "mark"], source, extra].concat();
            assert_eq!(
                parse(&args).err().unwrap().kind(),
                ErrorKind::ArgumentConflict
            );
        }
    }
    for args in [
        &["cs", "mark"][..],
        &["cs", "mark", "--dry-run"],
        &["cs", "mark", "o/r"],
        &["cs", "mark", "--status", "wip"],
    ] {
        assert_eq!(
            parse(args).err().unwrap().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }
}

#[test]
fn keep_details_uses_each_targets_own_note_and_tags() {
    let path = db_path("keep-details");
    for (target, note, tag) in [
        ("o/r", "read the guide", "policy"),
        ("o/r#2", "run tests", "offline"),
    ] {
        call(
            &path,
            &[
                "mark",
                target,
                "--status",
                "shortlist",
                "--note",
                note,
                "--tag",
                tag,
            ],
        )
        .unwrap();
    }
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE marks SET agent = 'scout', marked_at = 1000", [])
        .unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let out = call(
        &path,
        &[
            "mark",
            "o/r",
            "o/r#2",
            "--status",
            "info",
            "--keep-details",
            "--with-written",
        ],
    )
    .unwrap();
    assert_eq!(out["marked"], json!(["o/r", "o/r#2"]));
    assert_eq!(out["replaced"], before["marks"]);
    let after = call(&path, &["marks"]).unwrap();
    assert_eq!(out["written"], after["marks"]);
    for i in 0..2 {
        let old = &before["marks"][i];
        let new = &after["marks"][i];
        assert_eq!(new["target"], old["target"]);
        assert_eq!(new["note"], old["note"]);
        assert_eq!(new["tags"], old["tags"]);
        assert_eq!(new["status"], "info");
        assert_eq!(new["agent"], "a");
        assert_ne!(new["marked_at"], old["marked_at"]);
    }
    // An ordinary replacement still clears both fields and reports the old values.
    let out = call(&path, &["mark", "o/r", "o/r#2", "--status", "wip"]).unwrap();
    assert_eq!(
        out,
        json!({
            "marked":["o/r","o/r#2"], "status":"wip", "note":"", "tags":[],
            "agent":"a", "replaced":after["marks"]
        })
    );
    for mark in call(&path, &["marks"]).unwrap()["marks"]
        .as_array()
        .unwrap()
    {
        assert_eq!(mark["note"], "");
        assert_eq!(mark["tags"], json!([]));
    }
}

#[test]
fn tag_edits_keep_each_note_and_only_change_selected_tags() {
    let path = db_path("edit-tags");
    Store::open(&path).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            r#"INSERT INTO marks (repo, number, status, note, tags, agent, marked_at) VALUES
                ('o/r', 1, 'wip', '  合并 "一"  ', '["offline","pr:submitted"]', 'old', 1000),
                ('o/r', 2, 'wip', 'second', '["pr:merged","École:x","école:x"]', 'old', 1000);"#,
        )
        .unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let out = call(
        &path,
        &[
            "mark",
            "o/r#1",
            "o/r#2",
            "--status",
            "info",
            "--keep-details",
            "--remove-tag",
            " PR:Submitted ",
            "--remove-tag",
            "absent",
            "--add-tag",
            "PR:merged",
            "--add-tag",
            "pr:merged",
            "--with-written",
        ],
    )
    .unwrap();
    assert_eq!(out["replaced"], before["marks"]);
    assert!(out.get("tags").is_none() && out.get("note").is_none());
    let after = call(&path, &["marks"]).unwrap();
    assert_eq!(out["written"], after["marks"]);
    assert_eq!(out["written"][0]["tags"], json!(["offline", "pr:merged"]));
    assert_eq!(
        out["written"][1]["tags"],
        json!(["pr:merged", "École:x", "école:x"])
    );
    for i in 0..2 {
        let mark = &out["written"][i];
        assert_eq!(mark["note"], before["marks"][i]["note"]);
        assert_eq!(mark["agent"], "a");
        assert_eq!(mark["status"], "info");
        assert_ne!(mark["marked_at"], before["marks"][i]["marked_at"]);
    }
}

#[test]
fn tag_edits_roll_back_on_a_missing_or_invalid_second_mark() {
    let path = db_path("edit-rollback");
    call(&path, &["mark", "o/r", "--status", "info", "--note", "ok"]).unwrap();
    let edit = |status, flag| {
        let before = call(&path, &["marks"]).unwrap();
        let error = call(
            &path,
            &[
                "mark",
                "o/r",
                "o/r#2",
                "--status",
                status,
                "--keep-details",
                flag,
                "x",
            ],
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("o/r#2"));
        assert_eq!(call(&path, &["marks"]).unwrap(), before);
    };
    edit("wip", "--add-tag");
    edit("shortlist", "--remove-tag");
    call(&path, &["mark", "o/r#2", "--status", "wip"]).unwrap();
    edit("info", "--add-tag");
    edit("skip", "--add-tag");
}

#[test]
fn tag_edits_require_keep_details_and_disjoint_valid_tags() {
    let path = db_path("edit-args");
    call(&path, &["mark", "o/r", "--status", "wip"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    for flag in ["--add-tag", "--remove-tag"] {
        let mut args = vec!["cs", "mark", "o/r", "--status", "wip", flag, "bad tag"];
        assert_eq!(
            parse(&args).err().unwrap().kind(),
            ErrorKind::MissingRequiredArgument
        );
        // Clap waives a required flag that conflicts with one given, and --note
        // conflicts with --keep-details: the note would be dropped silently.
        assert_eq!(
            parse(&[&args[..], &["--note", "new"]].concat())
                .err()
                .unwrap()
                .kind(),
            ErrorKind::ArgumentConflict
        );
        args.push("--keep-details");
        assert!(call(&path, &args[1..])
            .unwrap_err()
            .to_string()
            .contains("bad tag"));
        for extra in [&["--tag", "x"][..], &["--note", ""], &["--if-unmarked"]] {
            assert_eq!(
                parse(&[&args[..], extra].concat()).err().unwrap().kind(),
                ErrorKind::ArgumentConflict
            );
        }
    }
    let error = call(
        &path,
        &[
            "mark",
            "o/r",
            "--status",
            "wip",
            "--keep-details",
            "--add-tag",
            " ÉCOLE ",
            "--remove-tag",
            "école",
        ],
    )
    .unwrap_err();
    assert!(error.to_string().contains("école"));
    assert_eq!(call(&path, &["marks"]).unwrap(), before);
}

#[test]
fn keep_details_checks_the_result_before_committing() {
    let path = db_path("keep-note");
    call(
        &path,
        &["mark", "o/r", "--status", "shortlist", "--note", "usable"],
    )
    .unwrap();
    let write = |status| {
        call(
            &path,
            &["mark", "o/r", "o/r#1", "--status", status, "--keep-details"],
        )
    };
    for note in [None, Some(""), Some("   "), Some("line\nbreak")] {
        if let Some(note) = note {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute("UPDATE marks SET note = ?1 WHERE number = 1", [note])
                .unwrap();
        }
        let before = call(&path, &["marks"]).unwrap();
        for status in ["skip", "info"] {
            let error = format!("{:#}", write(status).unwrap_err());
            assert!(error.contains("o/r#1") && error.contains("note"), "{error}");
            assert_eq!(call(&path, &["marks"]).unwrap(), before);
        }
        if note.is_none() {
            // No old mark supplies empty details when the new status allows them.
            let out = write("wip").unwrap();
            assert_eq!(out["replaced"], before["marks"]);
            let new = call(&path, &["marks", "o/r#1"]).unwrap();
            assert_eq!(new["marks"][0]["note"], "");
            assert_eq!(new["marks"][0]["tags"], json!([]));
        }
    }
}

#[test]
fn keep_details_conflicts_with_explicit_details() {
    for extra in [&["--note", ""][..], &["--note", "more"], &["--tag", "tag"]] {
        let mut args = vec!["cs", "mark", "o/r", "--status", "wip", "--keep-details"];
        args.extend(extra);
        assert_eq!(
            parse(&args).err().unwrap().kind(),
            ErrorKind::ArgumentConflict
        );
    }
}

#[test]
fn if_unchanged_requires_one_target_and_its_complete_mark() {
    let path = db_path("precondition");
    call(&path, &["mark", "o/r", "--status", "shortlist"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let saved = before["marks"][0].to_string();
    for (targets, expected, reason) in [
        (
            &["o/r", "o/r#1"][..],
            saved.as_str(),
            "--if-unchanged requires exactly one target",
        ),
        (
            &["o/r#1"],
            &saved,
            "--if-unchanged expects the mark for o/r#1",
        ),
        (
            &["o/r"],
            "null",
            "--if-unchanged expects a JSON mark object",
        ),
        (
            &["o/r"],
            r#"{"target":"o/r","note":"partial"}"#,
            "invalid --if-unchanged mark",
        ),
        (&["o/r"], "[]", "--if-unchanged expects a JSON mark object"),
    ] {
        for command in [&["mark", "--status", "wip"][..], &["unmark"]] {
            let args = [command, targets, &["--if-unchanged", expected]].concat();
            let error = call(&path, &args).unwrap_err();
            assert_eq!(error.to_string(), reason);
            assert_eq!(call(&path, &["marks"]).unwrap(), before);
        }
    }
}

#[test]
fn if_unmarked_is_for_one_target_and_no_other_check() {
    let path = db_path("if-unmarked");
    let args = ["mark", "o/r#1", "o/r#2", "--status", "wip", "--if-unmarked"];
    let error = call(&path, &args).unwrap_err().to_string();
    assert_eq!(error, "--if-unmarked requires exactly one target");
    assert_eq!(call(&path, &["marks"]).unwrap()["total"], 0);
    let mut args = vec!["cs", "mark", "o/r", "--status", "wip", "--if-unmarked"];
    args.extend(["--if-unchanged", "{}"]);
    assert_eq!(
        parse(&args).err().unwrap().kind(),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn unmark_file_requires_a_complete_distinct_mark_for_each_target() {
    let path = db_path("invalid-removals");
    let file = path.with_file_name("saved.json");
    let args = ["unmark", "--file", file.to_str().unwrap()];
    let saved = |target: &str| {
        json!({
            "target": target, "status": "wip", "note": "", "tags": [],
            "agent": "a", "marked_at": "2026-01-02T03:04:05Z"
        })
    };
    let first = saved("o/r#1");
    let mut object_status = saved("o/r#2");
    object_status["status"] = json!({"wip": null});
    for (bad, target) in [
        (object_status, Some("o/r#2")),
        (first.clone(), Some("o/r#1")),
        (saved("O/R#1"), Some("o/r#1")),
        (saved("O/R#2"), Some("o/r#2")),
        (saved("https://github.com/o/r/issues/2"), Some("o/r#2")),
        (saved("o/r.git#02"), Some("o/r.git#2")),
        (json!({"target":"o/r.git#2"}), Some("o/r.git#2")),
        (saved("o/r#0"), None),
        (json!({"target":"o/r#2","status":"wip"}), Some("o/r#2")),
        (
            json!(["o/r#2", "wip", "", [], "a", "2026-01-02T03:04:05Z"]),
            None,
        ),
        (Value::Null, None),
    ] {
        std::fs::write(&file, json!([first, bad]).to_string()).unwrap();
        let error = call(&path, &args).unwrap_err();
        let location = error.downcast_ref::<mark::Location>().unwrap();
        assert_eq!(location.entry, Some(2));
        assert_eq!(location.target.as_deref(), target);
    }
    for bytes in [&b"[]"[..], b"{}", b"[", b"[\xff]"] {
        std::fs::write(&file, bytes).unwrap();
        assert!(call(&path, &args).is_err());
    }
    assert!(!path.exists(), "invalid input opened the board");
}

#[test]
fn unmark_file_cannot_be_combined_with_positional_removal() {
    for extra in [&["o/r"][..], &["--if-unchanged", "-"]] {
        let argv = [&["cs", "unmark", "--file", "saved.json"][..], extra].concat();
        assert_eq!(
            parse(&argv).err().unwrap().kind(),
            ErrorKind::ArgumentConflict
        );
    }
    assert_eq!(
        parse(&["cs", "unmark"]).err().unwrap().kind(),
        ErrorKind::MissingRequiredArgument
    );
}

#[test]
fn unmark_file_rolls_back_after_a_database_error() {
    let path = db_path("rollback-removals");
    call(&path, &["mark", "o/r", "o/r#2", "--status", "wip"]).unwrap();
    let before = call(&path, &["marks"]).unwrap();
    let file = path.with_file_name("saved.json");
    std::fs::write(&file, before["marks"].to_string()).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_second BEFORE DELETE ON marks
             WHEN OLD.number = 2 AND NOT EXISTS (SELECT 1 FROM marks WHERE number = 0)
             BEGIN SELECT RAISE(ABORT, 'second delete failed'); END;",
        )
        .unwrap();
    let error = call(&path, &["unmark", "--file", file.to_str().unwrap()]).unwrap_err();
    assert!(
        format!("{error:#}").contains("second delete failed"),
        "{error:#}"
    );
    let location = error.downcast_ref::<mark::Location>().unwrap();
    assert_eq!(location.entry, Some(2));
    assert_eq!(location.target.as_deref(), Some("o/r#2"));
    assert_eq!(call(&path, &["marks"]).unwrap(), before);
}

#[test]
fn if_unchanged_does_not_treat_unreadable_tags_as_empty() {
    let path = db_path("broken-tags");
    call(&path, &["mark", "o/r", "--status", "shortlist"]).unwrap();
    let saved = call(&path, &["marks"]).unwrap()["marks"][0].to_string();
    let other = rusqlite::Connection::open(&path).unwrap();
    other
        .execute("UPDATE marks SET tags = 'broken'", [])
        .unwrap();
    let file = path.with_file_name("marks.json");
    let entry = format!(r#"[{{"target":"o/r","status":"wip","if_unchanged":{saved}}}]"#);
    std::fs::write(&file, entry).unwrap();
    let removals = path.with_file_name("saved.json");
    std::fs::write(&removals, format!("[{saved}]")).unwrap();
    for args in [
        &["mark", "o/r", "--status", "wip", "--if-unchanged", &saved][..],
        &["mark", "--file", file.to_str().unwrap()],
        &["unmark", "o/r", "--if-unchanged", &saved],
        &["unmark", "--file", removals.to_str().unwrap()],
    ] {
        let error = call(&path, args).unwrap_err();
        assert!(format!("{error:#}").contains("invalid tags"), "{error:#}");
        let tags: String = other
            .query_row("SELECT tags FROM marks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tags, "broken");
    }
}

#[test]
fn marking_needs_an_agent_name() {
    let path = db_path("anon");
    let db = path.to_str().unwrap();
    for bad in ["", "  ", "\t", "a\nb"] {
        let argv = [
            "cs", "--db", db, "--agent", bad, "mark", "o/r", "--status", "wip",
        ];
        assert!(run(parse(&argv).unwrap()).is_err(), "{bad:?} accepted");
    }
    assert_eq!(call(&path, &["marks"]).unwrap()["total"], 0);
    // Reads and unmark need no name; a name is recorded trimmed.
    for argv in [&["tags"][..], &["marks"], &["unmark", "o/r"]] {
        let mut all = vec!["cs", "--db", db, "--agent", ""];
        all.extend(argv);
        assert!(run(parse(&all).unwrap()).is_ok(), "{argv:?}");
    }
    let argv = [
        "cs", "--db", db, "--agent", " a ", "mark", "o/r", "--status", "wip",
    ];
    let out: Value = serde_json::from_str(&run(parse(&argv).unwrap()).unwrap()).unwrap();
    assert_eq!(out["agent"], "a");
}

#[test]
fn marks_by_trims_the_same_spaces_as_agent() {
    let path = db_path("padded-agent");
    let name = " 李  明 ";
    let db = path.to_str().unwrap();
    let argv = [
        "cs", "--db", db, "--agent", name, "mark", "o/r", "--status", "wip",
    ];
    run(parse(&argv).unwrap()).unwrap();
    for by in [name, "李  明", " 李  明", "李  明 "] {
        let out = call(&path, &["marks", "--by", by]).unwrap();
        assert_eq!(out["marks"][0]["agent"], "李  明");
    }
    for by in ["李 明", " "] {
        assert_eq!(call(&path, &["marks", "--by", by]).unwrap()["total"], 0);
    }
}

#[test]
fn the_default_database_is_state_db() {
    let path = default_db().unwrap();
    assert_eq!(path.file_name().unwrap(), "state.db");
    assert!(path.to_str().unwrap().contains("contrib-scout"), "{path:?}");
}

#[test]
fn agent_has_no_default() {
    let cli = parse(&["contrib-scout", "--db", "x", "tags"]).unwrap();
    // Without CONTRIB_SCOUT_AGENT in the test environment there is no name.
    if std::env::var_os("CONTRIB_SCOUT_AGENT").is_none() {
        assert_eq!(cli.agent, None);
    }
}

#[test]
fn a_mark_is_only_what_an_agent_said() {
    let path = db_path("board");
    let db = path.to_str().unwrap();
    let as_agent = |agent: &str, argv: &[&str]| -> Value {
        let mut all = vec!["cs", "--db", db, "--agent", agent];
        all.extend(argv);
        serde_json::from_str(&run(parse(&all).unwrap()).unwrap()).unwrap()
    };
    let wip = ["mark", "o/r#1", "o/r#2", "--status", "wip"];
    assert_eq!(as_agent("a", &wip)["replaced"], json!([]));
    // A `wip` stops nobody: b's goes over a's, and says so.
    let out = as_agent("b", &wip);
    assert_eq!(out["marked"], json!(["o/r#1", "o/r#2"]));
    let replaced = out["replaced"].as_array().unwrap();
    assert_eq!(replaced.len(), 2);
    assert_eq!(replaced[0]["agent"], "a");
    assert_eq!(replaced[0]["status"], "wip");
    for gone in [
        "held_by_others",
        "already_marked_by_you",
        "took_over_expired",
    ] {
        assert_eq!(out.get(gone), None, "{gone}");
    }
    // Nor does a conclusion: a `wip` goes over it, the writer's own included.
    let skip = ["mark", "o/r#1", "--status", "skip", "--note", "assigned"];
    assert_eq!(as_agent("b", &skip)["replaced"][0]["status"], "wip");
    let out = as_agent("b", &["mark", "o/r#1", "--status", "wip"]);
    assert_eq!(out["replaced"][0]["note"], "assigned");
    // Anyone removes any mark, and sees what it was.
    let out = as_agent("c", &["unmark", "o/r#1", "o/r#2", "o/r#3"]);
    let removed = out["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 2);
    assert!(removed.iter().all(|mark| mark["agent"] == "b"));
    assert_eq!(removed[0].get("expired"), None);
    assert_eq!(as_agent("c", &["marks"])["total"], 0);
}

#[test]
fn marks_and_unmarked_share_a_snapshot_during_insertion() {
    let path = wal_db("insert");
    let lookup = || call(&path, &["marks", "o/r#12", "--limit", "0"]).unwrap();
    write_after_first_read(&path, &["mark", "o/r#12", "--status", "wip"]);
    assert_eq!(
        lookup(),
        json!({"marks": [], "total": 0, "unmarked": ["o/r#12"]})
    );
    let next = lookup();
    assert_eq!(next["total"], 1);
    assert_eq!(next["marks"][0]["target"], "o/r#12");
    assert_eq!(next["unmarked"], json!([]));
}

#[test]
fn marks_and_unmarked_share_a_snapshot_during_removal() {
    let path = wal_db("remove");
    call(&path, &["mark", "o/r#12", "--status", "wip"]).unwrap();
    let lookup = || call(&path, &["marks", "o/r#12", "--limit", "0"]).unwrap();
    let before = lookup();
    assert_eq!(before["total"], 1);
    assert_eq!(before["unmarked"], json!([]));
    write_after_first_read(&path, &["unmark", "o/r#12"]);
    assert_eq!(lookup(), before);
    assert_eq!(
        lookup(),
        json!({"marks": [], "total": 0, "unmarked": ["o/r#12"]})
    );
}

/// WAL lets the second connection commit while the first still reads.
fn wal_db(name: &str) -> PathBuf {
    let path = db_path(name);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    path
}

fn write_after_first_read(path: &std::path::Path, argv: &'static [&'static str]) {
    let path = path.to_owned();
    store::AFTER_MARK_READ.set(Some(Box::new(move || {
        call(&path, argv).unwrap();
    })));
}

fn listed(out: &Value) -> Vec<&str> {
    out["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["target"].as_str().unwrap())
        .collect()
}

#[test]
fn marks_are_filtered_and_unmarked_targets_named() {
    let path = db_path("filters");
    call(
        &path,
        &[
            "mark",
            "o/a",
            "--status",
            "skip",
            "--note",
            "no PRs",
            "--tag",
            "pr:not-accepted",
        ],
    )
    .unwrap();
    call(&path, &["mark", "o/b#3", "--status", "shortlist"]).unwrap();
    let all = call(&path, &["marks"]).unwrap();
    assert_eq!(all["total"], 2);
    assert_eq!(all.get("unmarked"), None);
    for (argv, expected) in [
        (&["marks", "--repo", "O/B"][..], &["o/b#3"][..]),
        (&["marks", "--status", "skip"], &["o/a"]),
        (&["marks", "--tag", "PR:Not-Accepted"], &["o/a"]),
        (&["marks", "--by", "a", "--status", "shortlist"], &["o/b#3"]),
        (&["marks", "--by", "b"], &[]),
        (&["marks", "o/b#3", "o/c"], &["o/b#3"]),
    ] {
        assert_eq!(listed(&call(&path, argv).unwrap()), expected, "{argv:?}");
    }
    // `unmarked` is about the targets, not about the filters.
    let out = call(&path, &["marks", "o/a", "o/c#1", "--by", "b"]).unwrap();
    assert_eq!(out["marks"], json!([]));
    assert_eq!(out["unmarked"], json!(["o/c#1"]));
    assert_eq!(
        call(&path, &["tags"]).unwrap()["tags"],
        json!({"pr:not-accepted": 1})
    );
}

#[test]
fn marks_match_kind_and_literal_notes_beyond_the_default_page() {
    let path = db_path("older-policy");
    let text = "暂缓 [PR_1] 50%";
    call(
        &path,
        &[
            "mark", "o/r", "--status", "info", "--note", text, "--tag", "policy",
        ],
    )
    .unwrap();
    let issues: Vec<_> = (1..=101).map(|n| format!("o/r#{n}")).collect();
    let mut args = vec![
        "mark",
        "--status",
        "info",
        "--note",
        "暂缓 P 50",
        "--tag",
        "policy",
    ];
    args.extend(issues.iter().map(String::as_str));
    call(&path, &args).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE marks SET marked_at = 1 WHERE number = 0", [])
        .unwrap();

    let before = call(&path, &["marks", "--limit", "0"]).unwrap();
    assert_eq!(listed(&before)[101], "o/r");
    for filter in [["--kind", "repo"], ["--note-contains", "缓 [PR_1] 50%"]] {
        let args = [
            &[
                "marks", "--repo", "O/R", "--status", "info", "--by", "a", "--tag", "policy",
                "--limit", "1",
            ][..],
            &filter,
        ]
        .concat();
        let out = call(&path, &args).unwrap();
        assert_eq!(out["total"], 1);
        assert_eq!(out["marks"], json!([before["marks"][101]]));
        assert_eq!(out["marks"][0]["note"], text);
    }
    for needle in ["pr", "policy", "o/r", "a", "[PR_1]  50%"] {
        assert_eq!(
            call(&path, &["marks", "--note-contains", needle]).unwrap()["total"],
            0
        );
    }
    assert_eq!(call(&path, &["marks", "--limit", "0"]).unwrap(), before);
}

#[test]
fn marks_require_all_tags_and_exclude_any_on_the_row_itself() {
    let path = db_path("own-tags");
    let mark = ["mark", "--status", "shortlist"];
    let both = ["--tag", "Ready", "--tag", "École"];
    for rest in [
        &["o/r#2", "--tag", "has-pr"][..],
        &["o/r#3", "--tag", "taken"],
        &["o/r#4"],
    ] {
        call(&path, &[&mark[..], &both, rest].concat()).unwrap();
    }
    call(
        &path,
        &[&mark[..], &["o/r", "o/r#1", "--tag", "ready"]].concat(),
    )
    .unwrap();
    call(&path, &[&mark[..], &["o/r#5"]].concat()).unwrap();
    let exclude = ["marks", "--without-tag", "HAS-PR", "--without-tag", "taken"];
    let out = call(&path, &exclude).unwrap();
    assert_eq!(out["total"], 4);
    assert!(listed(&out).contains(&"o/r#5"));
    let require = [
        "--tag", "ready", "--tag", "READY", "--tag", "école", "--limit", "1",
    ];
    let out = call(&path, &[&exclude[..], &require].concat()).unwrap();
    assert_eq!(out["total"], 1);
    assert_eq!(listed(&out), ["o/r#4"]);
    for flag in ["--tag", "--without-tag", "--repo-tag"] {
        assert!(call(&path, &["marks", flag, "bad tag"])
            .unwrap_err()
            .to_string()
            .contains("bad tag"));
    }
    assert!(parse(&["cs", "marks", "--kind", "repos"]).is_err());
}

#[test]
fn marks_match_older_tag_spellings_without_changing_them() {
    let path = db_path("old-tag-spelling");
    call(&path, &["mark", "o/r", "o/r#1", "--status", "shortlist"]).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    // Older writers lowercased ASCII only. An unrelated invalid tag must not spoil a read.
    for tags in [json!(["École:x"]), json!(["bad tag", "École:x"])] {
        conn.execute("UPDATE marks SET tags = ?1", [tags.to_string()])
            .unwrap();
        let args = ["marks", "--kind", "issue", "--with-repo"];
        let before = call(&path, &args).unwrap();
        assert_eq!(before["marks"][0]["tags"], tags);
        assert_eq!(before["repo_marks"]["o/r"]["tags"], tags);
        let query = |flag| call(&path, &[&args[..], &[flag, "école:x"]].concat()).unwrap();
        let own = query("--tag");
        let excluded = query("--without-tag");
        let parent = query("--repo-tag");
        assert_eq!(
            [&own["total"], &excluded["total"], &parent["total"]],
            [1, 0, 1]
        );
        assert_eq!(own, before);
        assert_eq!(parent, before);
        assert_eq!(call(&path, &args).unwrap(), before);
    }
}

#[test]
fn with_repo_keeps_parent_marks_separate_from_the_requested_targets() {
    let path = db_path("repo-marks");
    call(
        &path,
        &["mark", "o/a", "o/b", "--status", "skip", "--note", "no PRs"],
    )
    .unwrap();
    call(
        &path,
        &[
            "mark",
            "o/a#1",
            "o/a#2",
            "o/c#3",
            "--status",
            "shortlist",
            "--tag",
            "ready",
        ],
    )
    .unwrap();
    let parents = call(&path, &["marks", "o/a", "o/b"]).unwrap();
    let expected = json!({"o/a": parents["marks"][0], "o/b": parents["marks"][1], "o/c": null});
    let targets = [
        "marks",
        "O/A#1",
        "https://github.com/o/a/issues/1",
        "o/a#2",
        "o/b#4",
        "o/c#3",
        "o/d",
        "O/B#4",
    ];
    for filters in [
        &["--limit", "1"][..],
        &["--repo", "o/a"],
        &["--status", "shortlist"],
        &["--tag", "ready"],
        &["--by", "another"],
        &["--kind", "repo", "--oldest-first"],
        &["--repo-tag", "missing", "--round-robin-repos"],
        &["--without-tag", "READY", "--note-contains", "missing"],
    ] {
        let mut args = targets.to_vec();
        args.extend_from_slice(filters);
        let plain = call(&path, &args).unwrap();
        assert_eq!(plain.get("repo_marks"), None);
        assert_eq!(plain["unmarked"], json!(["o/b#4", "o/d"]));
        if filters[0] == "--limit" {
            assert_eq!(plain["total"], 3);
            assert_eq!(plain["marks"].as_array().unwrap().len(), 1);
        }
        args.push("--with-repo");
        let mut out = call(&path, &args).unwrap();
        let repo_marks = out.as_object_mut().unwrap().remove("repo_marks").unwrap();
        assert_eq!(repo_marks, expected, "{filters:?}");
        assert_eq!(out, plain, "{filters:?}");
    }

    // A repository contributes no parent.
    let out = call(&path, &["marks", "o/a", "--with-repo"]).unwrap();
    assert_eq!(out["repo_marks"], json!({}));
}

#[test]
fn with_repo_adds_the_parents_of_the_issues_a_listing_returns() {
    let path = db_path("listed-repo-marks");
    let mark = ["mark", "--status"];
    // Another agent's mark on the repository, which no filter below matches.
    let db = path.to_str().unwrap();
    let rules = [
        "cs", "--db", db, "--agent", "b", "mark", "O/A", "--status", "info", "--note", "one PR",
    ];
    run(parse(&rules).unwrap()).unwrap();
    for rest in [
        &["skip", "--note", "no PRs", "o/c", "o/d"][..],
        &["shortlist", "--tag", "ready", "O/A#1", "o/a#2", "o/b#3"],
    ] {
        call(&path, &[&mark, rest].concat()).unwrap();
    }
    let rules = &call(&path, &["marks", "o/a"]).unwrap()["marks"][0];
    assert_eq!(rules["agent"], "b");

    let both = json!({"o/a": rules, "o/b": null});
    for (filters, total, rows, expected) in [
        (&["--status", "shortlist", "--limit", "0"][..], 3, 3, &both),
        (&["--tag", "ready"], 3, 3, &both),
        (&["--by", "a"], 5, 5, &both),
        (&[], 6, 6, &both),
        // Only the rows that are left count: here o/a#1, then o/b#3.
        (
            &["--status", "shortlist", "--limit", "1"],
            3,
            1,
            &json!({"o/a": rules}),
        ),
        (
            &["--tag", "ready", "--repo", "O/B"],
            1,
            1,
            &json!({"o/b": null}),
        ),
        // Repositories only, and nothing at all.
        (&["--status", "skip"], 2, 2, &json!({})),
        (&["--status", "wip"], 0, 0, &json!({})),
    ] {
        let mut args = [&["marks"], filters].concat();
        let plain = call(&path, &args).unwrap();
        assert_eq!(plain["total"], total, "{filters:?}");
        assert_eq!(plain["marks"].as_array().unwrap().len(), rows);
        assert_eq!(plain.get("repo_marks"), None);
        args.push("--with-repo");
        let mut out = call(&path, &args).unwrap();
        let repo_marks = out.as_object_mut().unwrap().remove("repo_marks").unwrap();
        assert_eq!(&repo_marks, expected, "{filters:?}");
        assert_eq!(out, plain, "{filters:?}");
    }
}

#[test]
fn marks_filter_by_parent_in_the_same_snapshot_and_attach_only_the_page() {
    let path = wal_db("parent-tags");
    let db = path.to_str().unwrap();
    let agent = ["cs", "--db", db, "--agent", "b"];
    let rules = [
        "mark",
        "o/b",
        "o/c",
        "--status",
        "info",
        "--note",
        "policy",
        "--tag",
        "ai:allowed",
    ];
    run(parse(&[&agent[..], &rules].concat()).unwrap()).unwrap();
    call(&path, &["mark", "o/a", "--status", "shortlist"]).unwrap();
    let ready = ["mark", "--status", "shortlist", "--tag", "ready"];
    // One parent lacks the tag and another is missing. The issues' own tags never qualify.
    let own = ["o/a#1", "o/d#1", "--tag", "ai:allowed"];
    let deferred = ["o/b#1", "o/b#2", "o/c#1", "--note", "defer!"];
    call(&path, &[&ready[..], &own].concat()).unwrap();
    call(&path, &[&ready[..], &deferred].concat()).unwrap();
    let filters = ["marks", "--repo-tag", "AI:allowed"];
    let plain = call(&path, &filters).unwrap();
    assert_eq!(listed(&plain), ["o/b#1", "o/b#2", "o/c#1"]);
    assert!(plain.get("repo_marks").is_none());
    let issues = ["--kind", "issue", "--status", "shortlist", "--by", "a"];
    let tags = ["--tag", "ready", "--without-tag", "ai:allowed"];
    let page = ["--note-contains", "fer!", "--with-repo", "--limit", "1"];
    let args = [&filters[..], &issues, &tags, &page].concat();
    write_after_first_read(&path, &["unmark", "o/b"]);
    let out = call(&path, &args).unwrap();
    assert_eq!(out["total"], 3);
    assert_eq!(listed(&out), ["o/b#1"]);
    assert_eq!(out["repo_marks"].as_object().unwrap().len(), 1);
    assert_eq!(out["repo_marks"]["o/b"]["agent"], "b");
    let next = call(&path, &args).unwrap();
    assert_eq!(next["total"], 1);
    assert_eq!(listed(&next), ["o/c#1"]);
}

#[test]
fn with_repo_reads_the_parent_in_the_same_snapshot() {
    let path = wal_db("parent-snapshot");
    call(&path, &["mark", "o/r", "--status", "info", "--note", "old"]).unwrap();
    let lookup = || call(&path, &["marks", "o/r#1", "--with-repo"]).unwrap();
    write_after_first_read(&path, &["unmark", "o/r"]);
    let out = lookup();
    assert_eq!(out["unmarked"], json!(["o/r#1"]));
    assert_eq!(out["repo_marks"]["o/r"]["note"], "old");
    assert_eq!(lookup()["repo_marks"], json!({"o/r": null}));
}

#[test]
fn with_repo_reads_a_listing_and_its_parents_in_the_same_snapshot() {
    let path = wal_db("listing-snapshot");
    call(&path, &["mark", "o/r", "--status", "info", "--note", "old"]).unwrap();
    call(&path, &["mark", "o/r#1", "--status", "shortlist"]).unwrap();
    let lookup = || call(&path, &["marks", "--status", "shortlist", "--with-repo"]).unwrap();
    write_after_first_read(&path, &["unmark", "o/r"]);
    assert_eq!(lookup()["repo_marks"]["o/r"]["note"], "old");
    assert_eq!(lookup()["repo_marks"], json!({"o/r": null}));
}

#[test]
fn duplicate_targets_are_processed_once() {
    let path = db_path("duplicates");
    let targets = [
        "o/r#5",
        "O/R#5",
        "https://github.com/o/r/issues/5#issuecomment-1",
        "o/r",
    ];
    let mut argv = vec!["mark", "--status", "skip", "--note", "taken"];
    argv.extend(targets);
    let out = call(&path, &argv).unwrap();
    assert_eq!(out["marked"], json!(["o/r#5", "o/r"]));
    let mut argv = vec!["unmark"];
    argv.extend(targets);
    let out = call(&path, &argv).unwrap();
    let removed = out["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 2);
    assert_eq!(removed[0]["target"], "o/r#5");
    assert_eq!(removed[0]["note"], "taken");
}

#[test]
fn named_marks_read_only_requested_keys_and_needed_parents() {
    let path = db_path("named-marks");
    call(
        &path,
        &[
            "mark", "o/r", "o/r#2", "o/r#10", "u/v#1", "u/v#2", "--status", "wip",
        ],
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("UPDATE marks SET status = 'archived' WHERE number = 1", [])
        .unwrap();
    conn.execute("UPDATE marks SET marked_at = 1 WHERE repo = 'o/r'", [])
        .unwrap();
    let named = ["marks", "o/r#10", "u/v#2", "o/r#2", "o/r#3"];
    assert_eq!(
        listed(&call(&path, &named).unwrap()),
        ["u/v#2", "o/r#2", "o/r#10"]
    );
    let oldest = call(&path, &[&named[..], &["--oldest-first"]].concat()).unwrap();
    assert_eq!(listed(&oldest), ["o/r#2", "o/r#10", "u/v#2"]);
    let filtered = call(&path, &[&named[..], &["--repo", "o/r"]].concat()).unwrap();
    assert_eq!(listed(&filtered), ["o/r#2", "o/r#10"]);
    assert_eq!(filtered["unmarked"], json!(["o/r#3"]));
    for args in [&["marks"][..], &["marks", "u/v#1"]] {
        let err = call(&path, args).unwrap_err();
        assert!(format!("{err:#}").contains("archived"), "{err:#}");
    }
    conn.execute(
        "UPDATE marks SET marked_at = 1700000000000 WHERE number = 0",
        [],
    )
    .unwrap();
    assert!(call(&path, &["marks", "o/r#2", "--repo", "o/r"]).is_ok());
    assert!(call(&path, &["marks", "o/r#2", "--with-repo"]).is_err());
    assert!(call(&path, &["marks", "o/r#2", "--repo-tag", "ready"]).is_err());
}

#[test]
fn marks_order_before_limiting_and_keep_numeric_ties_within_each_repo() {
    let path = db_path("order");
    call(
        &path,
        &[
            "mark",
            "o/a#3",
            "o/b#10",
            "o/b#2",
            "o/b#1",
            "o/c#1",
            "o/a#1",
            "o/b",
            "o/c#2",
            "--status",
            "shortlist",
        ],
    )
    .unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE marks SET marked_at = CASE
             WHEN repo = 'o/b' OR (repo = 'o/c' AND number = 1) THEN 1 ELSE 2 END",
            [],
        )
        .unwrap();
    let newest = call(&path, &["marks"]).unwrap();
    assert_eq!(
        listed(&newest),
        ["o/a#1", "o/a#3", "o/c#2", "o/b", "o/b#1", "o/b#2", "o/b#10", "o/c#1"]
    );
    let oldest = [
        "marks",
        "--oldest-first",
        "--kind",
        "issue",
        "--limit",
        "2",
        "--with-repo",
    ];
    for (rest, total) in [(&[][..], 7), (&["--repo", "o/b"], 3)] {
        let out = call(&path, &[&oldest[..], rest].concat()).unwrap();
        assert_eq!(out["total"], total);
        assert_eq!(listed(&out), ["o/b#1", "o/b#2"]);
        assert_eq!(out["repo_marks"], json!({"o/b": newest["marks"][3]}));
    }
    let one = call(
        &path,
        &["marks", "--repo", "o/c", "--oldest-first", "--limit", "1"],
    )
    .unwrap();
    assert_eq!(listed(&one), ["o/c#1"]);
    let round = ["--round-robin-repos"];
    let page = call(&path, &[&oldest[..], &round].concat()).unwrap();
    assert_eq!(page["total"], 7);
    assert_eq!(listed(&page), ["o/b#1", "o/c#1"]);
    assert_eq!(
        page["repo_marks"],
        json!({"o/b": newest["marks"][3], "o/c": null})
    );
    let all = call(&path, &["marks", "--round-robin-repos", "--limit", "0"]).unwrap();
    assert_eq!(
        listed(&all),
        ["o/a#1", "o/c#2", "o/b", "o/a#3", "o/c#1", "o/b#1", "o/b#2", "o/b#10"]
    );
    let single = ["marks", "--repo", "o/b"];
    assert_eq!(
        call(&path, &[&single[..], &round].concat()).unwrap(),
        call(&path, &single).unwrap()
    );
}

#[test]
fn marks_limit_keeps_the_total() {
    let path = db_path("marks-limit");
    call(
        &path,
        &[
            "mark",
            "o/r#1",
            "o/r#2",
            "o/r#3",
            "o/r#4",
            "o/r#5",
            "--status",
            "shortlist",
        ],
    )
    .unwrap();
    let two = call(&path, &["marks", "--limit", "2"]).unwrap();
    assert_eq!(two["total"], 5);
    assert_eq!(two["marks"].as_array().unwrap().len(), 2);
    let all = call(&path, &["marks", "--limit", "0"]).unwrap();
    assert_eq!(all["marks"].as_array().unwrap().len(), 5, "0: all");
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
    let preview = error(&["cs", "mark", "--dry-run"]);
    assert!(
        preview.contains("--file") && preview.contains("--stdin"),
        "{preview}"
    );
    assert!(
        !preview.contains("--status") && !preview.contains("<TARGETS>"),
        "{preview}"
    );
    let target = error(&["cs", "unmark", "nope"]);
    assert!(target.contains("expected owner/repo"), "{target}");
    let kind = error(&["cs", "search", "code", "x"]);
    assert!(kind.contains("invalid value 'code'"), "{kind}");
    for missing in [&["cs"][..], &["cs", "--db", "x"]] {
        let message = error(missing);
        assert!(message.contains("subcommand"), "{message}");
        assert!(!message.contains("Mark repositories"), "{message}");
    }
    assert!(error(&["cs", "search"]).contains("<KIND>"));
    // Commands of 0.6 are gone like any unknown word.
    for removed in ["policy", "issues", "issue", "maintainers"] {
        let message = error(&["cs", removed, "o/r"]);
        assert!(message.contains("unrecognized subcommand"), "{message}");
    }
    assert!(parse(&["cs", "--refresh", "tags"]).is_err());
    for shown in [["cs", "--help"], ["cs", "--version"]] {
        let kind = parse(&shown).err().unwrap().kind();
        assert!(matches!(
            kind,
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
        ));
    }
}
