//! The built command from outside: exit codes, what `gh` is sent, and many
//! processes on one database.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

/// A new, empty directory for one test.
fn temp_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "contrib-scout-cli-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn command(db: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contrib-scout"));
    command
        .env("CONTRIB_SCOUT_DB", db)
        .env("CONTRIB_SCOUT_GH", db.with_file_name("no-gh-here"))
        .env_remove("CONTRIB_SCOUT_AGENT");
    command
}

fn answer(output: &Output) -> (Option<i32>, Value) {
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    (
        output.status.code(),
        serde_json::from_str(&text).expect(&text),
    )
}

fn run(db: &Path, args: &[&str]) -> (Option<i32>, Value) {
    answer(&command(db).args(args).output().unwrap())
}

fn lookup_error(command: &mut Command, db: &Path, operation: &str) -> String {
    let output = command.args(["marks", "o/r", "o/r#12"]).output().unwrap();
    let (code, answer) = answer(&output);
    assert_eq!(code, Some(1), "{answer}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let message = answer["error"].as_str().unwrap();
    assert_eq!(answer, json!({ "error": message }));
    assert!(message.contains(operation), "{message}");
    assert_eq!(
        message.matches(&db.display().to_string()).count(),
        1,
        "{message}"
    );
    message.to_owned()
}

#[test]
fn database_directory_failure_names_the_whole_path() {
    let file = temp_dir("parent").join("file");
    std::fs::write(&file, "keep").unwrap();
    let db = file.join("state.db");
    lookup_error(&mut command(&db), &db, "creating the parent directory");
    assert_eq!(std::fs::read(file).unwrap(), b"keep");
}

#[test]
fn database_open_failure_reports_the_flag_path_once_without_falling_back() {
    let dir = temp_dir("open");
    let db = dir.join("board with spaces.db");
    std::fs::create_dir(&db).unwrap();
    // SQLite can return an extended CANTOPEN code for a directory.
    let code = rusqlite::Connection::open(&db)
        .err()
        .unwrap()
        .sqlite_extended_error_code()
        .unwrap();
    let other = dir.join("unused.db");
    let message = lookup_error(command(&other).arg("--db").arg(&db), &db, "opening");
    assert!(
        message.contains(&format!("SQLite error {code}:")),
        "{message}"
    );
    assert_eq!(
        message.matches("unable to open database file").count(),
        1,
        "{message}"
    );
    for hint in [
        "Check access to the file and its parent directory",
        "--db",
        "CONTRIB_SCOUT_DB",
    ] {
        assert!(message.contains(hint), "{message}");
    }
    assert!(!other.exists());
}

#[test]
fn database_failure_after_opening_names_the_path_once() {
    let db = temp_dir("write").join("state.db");
    let mark = ["--agent", "a", "mark", "o/r", "--status", "wip"];
    assert_eq!(run(&db, &mark).0, Some(0));
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER closed BEFORE INSERT ON marks BEGIN SELECT RAISE(ABORT, 'board closed'); END",
        )
        .unwrap();
    let (code, answer) = run(&db, &mark);
    assert_eq!(code, Some(1), "{answer}");
    let message = answer["error"].as_str().unwrap();
    assert!(message.starts_with("o/r: using "), "{message}");
    assert!(answer.get("entry").is_none());
    for once in [db.display().to_string(), "board closed".to_owned()] {
        assert_eq!(message.matches(&once).count(), 1, "{message}");
    }
    let (code, error) = mark_stdin(&db, r#"[{"target":"O/R","status":"wip"}]"#);
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error["entry"], 1);
    assert_eq!(error["target"], "o/r");
    let message = error["error"].as_str().unwrap();
    assert!(message.contains("board closed") && message.contains(&db.display().to_string()));
}

#[cfg(windows)]
#[test]
fn database_path_with_an_unpaired_surrogate_is_reported_once() {
    use std::os::windows::ffi::OsStringExt;
    let db = temp_dir("invalid").join(std::ffi::OsString::from_wide(&[0xd800]));
    lookup_error(&mut command(&db), &db, "opening");
}

#[test]
fn database_inspection_failure_names_the_environment_path() {
    let db = temp_dir("inspect").join("board.db");
    let contents = b"this is not a SQLite database";
    std::fs::write(&db, contents).unwrap();
    let message = lookup_error(&mut command(&db), &db, "checking");
    assert!(message.contains("SQLite error 26:"), "{message}");
    assert_eq!(
        message.matches("file is not a database").count(),
        1,
        "{message}"
    );
    assert!(!message.contains("Check access"), "{message}");
    assert_eq!(std::fs::read(db).unwrap(), contents);
}

#[test]
fn database_initialization_failure_keeps_the_specific_sqlite_message() {
    let db = temp_dir("initialize").join("board.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE t(x); CREATE INDEX marks ON t(x);")
        .unwrap();
    let message = lookup_error(&mut command(&db), &db, "creating the marks table");
    assert!(
        message.contains("SQLite error 1: there is already an index named marks"),
        "{message}"
    );
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 0);
}

// Windows resolves the roaming data directory through the OS, even with APPDATA set.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn database_failure_names_the_default_path() {
    let home = temp_dir("default").canonicalize().unwrap();
    let data = home.join("Library/Application Support");
    let db = data.join("contrib-scout/state.db");
    std::fs::create_dir_all(&db).unwrap();
    let mut cmd = command(&db);
    cmd.env_remove("CONTRIB_SCOUT_DB")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &data);
    lookup_error(&mut cmd, &db, "opening");
}

#[test]
fn a_command_line_it_cannot_read_exits_2_and_a_refused_call_exits_1() {
    let db = temp_dir("exit").join("state.db");
    for unknown in ["unknown-command", "policy", "issue"] {
        let (code, answer) = run(&db, &[unknown, "o/r#1"]);
        assert_eq!(code, Some(2), "{answer}");
        let message = answer["error"].as_str().unwrap();
        assert!(message.contains(unknown), "{message}");
    }
    let (code, answer) = run(&db, &["search", "code", "x"]);
    assert_eq!(code, Some(2), "{answer}");

    // Read, then refused: marking needs an agent name.
    let (code, answer) = run(&db, &["mark", "o/r", "--status", "skip", "--note", "x"]);
    assert_eq!(code, Some(1), "{answer}");
    assert!(answer["error"]
        .as_str()
        .unwrap()
        .contains("CONTRIB_SCOUT_AGENT"));

    for (agent, note, flag) in [
        ("a", "bad\x1b[31m", "--note"),
        ("a\tb", "ok", "--agent"),
        ("a", "ok\t", "--note"),
        ("a\u{2028}b", "ok", "--agent"),
        ("a\u{2029}b", "ok", "--agent"),
        ("a", "x\u{2028}y", "--note"),
        ("a", "x\u{2029}y", "--note"),
    ] {
        let (code, answer) = run(
            &db,
            &[
                "--agent", agent, "mark", "o/r", "--status", "info", "--note", note,
            ],
        );
        assert_eq!(code, Some(1));
        assert_eq!(
            answer["error"],
            format!("{flag} must be one line without control characters")
        );
    }

    // A search without gh says how to get it.
    let (code, answer) = run(&db, &["search", "repos", "x"]);
    assert_eq!(code, Some(1), "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("gh not found"));
}

#[test]
fn a_failed_stdout_reports_that_the_mark_may_have_committed() {
    let dir = temp_dir("stdout");
    let db = dir.join("state.db");
    let file = dir.join("result");
    std::fs::write(&file, "keep").unwrap();
    let output = command(&db)
        .args(["--agent", "a", "mark", "o/r", "--status", "wip"])
        .stdout(std::fs::File::open(&file).unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(
        message.contains("stdout") && message.contains("committed"),
        "{message}"
    );
    assert_eq!(std::fs::read(file).unwrap(), b"keep");
    assert_eq!(run(&db, &["marks"]).1["marks"][0]["target"], "o/r");
}

#[test]
fn a_reader_that_stops_early_keeps_the_command_exit_code() {
    let db = temp_dir("pipe").join("state.db");
    for (arg, code) in [("marks", 0), ("unknown-command", 2)] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = command(&db).arg(arg).stdout(writer).output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    }
}

const LAST_ISSUE: &str = "o/r#9223372036854775807";

fn mark_repo_and_last_issue(db: &Path) {
    let (code, _) = run(
        db,
        &[
            "--agent",
            "a",
            "mark",
            "o/r",
            LAST_ISSUE,
            "--status",
            "shortlist",
        ],
    );
    assert_eq!(code, Some(0));
}

#[test]
fn invalid_issue_numbers_leave_the_board_unchanged() {
    let db = temp_dir("range").join("state.db");
    mark_repo_and_last_issue(&db);
    let before = run(&db, &["marks"]);
    assert_eq!(before.1["total"], 2);
    for bad in ["o/r#0", "o/r#9223372036854775808"] {
        for args in [
            &["--agent", "b", "mark", "o/r", bad, "--status", "wip"][..],
            &["unmark", LAST_ISSUE, bad],
            &["marks", bad],
        ] {
            let (code, answer) = run(&db, args);
            assert_eq!(code, Some(2), "{args:?}: {answer}");
            assert!(answer["error"].as_str().unwrap().contains(bad));
            assert_eq!(run(&db, &["marks"]), before);
        }
    }
    for target in ["o/r", LAST_ISSUE] {
        let (code, answer) = run(&db, &["marks", target]);
        assert_eq!(code, Some(0));
        assert_eq!(answer["marks"][0]["target"], target);
        assert_eq!(answer["unmarked"], json!([]));
    }
}

#[test]
fn a_listing_with_repository_marks_never_asks_gh() {
    let db = temp_dir("local").join("state.db");
    mark_repo_and_last_issue(&db);
    // `run` names a gh that does not exist.
    let (code, answer) = run(&db, &["marks", "--limit", "0", "--with-repo"]);
    assert_eq!(code, Some(0), "{answer}");
    assert_eq!(answer["repo_marks"]["o/r"]["target"], "o/r");
    let (code, answer) = run(
        &db,
        &[
            "marks",
            "--kind",
            "issue",
            "--repo-tag",
            "ready",
            "--without-tag",
            "taken",
            "--note-contains",
            "defer",
            "--oldest-first",
            "--round-robin-repos",
            "--with-repo",
        ],
    );
    assert_eq!(code, Some(0), "{answer}");
    assert_eq!(answer, json!({"marks": [], "total": 0, "repo_marks": {}}));
}

/// A stand-in for `gh` in `dir`. It records its arguments on one line in
/// `args.txt` and the environment this tool sets in `env.txt`, then prints
/// `out.json`; or, when `fail.txt` exists, prints that to stderr and fails.
fn stand_in_gh(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let program = dir.join("gh.cmd");
        let script = concat!(
            "@echo off\r\n",
            ">\"%~dp0args.txt\" echo %*\r\n",
            ">\"%~dp0env.txt\" echo %GH_HOST% [%CLICOLOR_FORCE%%GH_FORCE_TTY%]\r\n",
            "if exist \"%~dp0fail.txt\" (type \"%~dp0fail.txt\" 1>&2 & exit /b 1)\r\n",
            "type \"%~dp0out.json\"\r\n",
        );
        std::fs::write(&program, script).unwrap();
        program
    } else {
        let program = dir.join("gh");
        let script = concat!(
            "#!/bin/sh\n",
            "dir=$(dirname \"$0\")\n",
            "printf '%s\\n' \"$*\" > \"$dir/args.txt\"\n",
            "printf '%s\\n' \"$GH_HOST [${CLICOLOR_FORCE-}${GH_FORCE_TTY-}]\" > \"$dir/env.txt\"\n",
            "if [ -f \"$dir/fail.txt\" ]; then cat \"$dir/fail.txt\" >&2; exit 1; fi\n",
            "cat \"$dir/out.json\"\n",
        );
        std::fs::write(&program, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        program
    }
}

/// A line the stand-in recorded, without the quotes `cmd` needs around some
/// arguments.
fn recorded(dir: &Path, file: &str) -> String {
    let text = std::fs::read_to_string(dir.join(file)).unwrap();
    text.trim().replace('"', "")
}

#[test]
fn annotate_preserves_numbers_outside_the_issue_identity() {
    let dir = temp_dir("annotate-numbers");
    let input = dir.join("issues.json");
    std::fs::write(
        &input,
        r#"[{"number":1,"external_id":18446744073709551617,"extra":[0.1234567890123456789]}]"#,
    )
    .unwrap();
    let output = command(&dir.join("state.db"))
        .args(["annotate", "issues", "--repo", "o/r"])
        .stdin(std::fs::File::open(input).unwrap())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{text}");
    assert!(text.contains("18446744073709551617"), "{text}");
    assert!(text.contains("0.1234567890123456789"), "{text}");
}

#[test]
fn annotate_is_an_offline_search_over_the_given_issues() {
    let dir = temp_dir("annotate");
    let db = dir.join("state.db");
    mark_repo_and_last_issue(&db);
    let before = run(&db, &["marks"]);
    let input = dir.join("out.json");
    // Only search gets a working gh.
    let annotate = |text: &str, args: &[&str]| {
        std::fs::write(&input, text).unwrap();
        let output = command(&db)
            .args(["annotate", "issues"])
            .args(args)
            .stdin(std::fs::File::open(&input).unwrap())
            .output()
            .unwrap();
        assert!(output.stderr.is_empty(), "{output:?}");
        answer(&output)
    };
    assert_eq!(annotate("[]", &[]), (Some(0), json!([])));
    let issue = json!({"number": i64::MAX, "repository": {"nameWithOwner": "O/R"}, "title": "one"});
    let other = json!({"number": 2, "repository": {"nameWithOwner": "x/y"},
        "mark": {"status": "skip"}, "repo_mark": "old", "extra": [1, 2]});
    let rows = json!([issue, other, issue]);
    let (code, results) = annotate(&rows.to_string(), &[]);
    assert_eq!(code, Some(0), "{results}");
    let search = command(&db)
        .env("CONTRIB_SCOUT_GH", stand_in_gh(&dir))
        .args(["search", "issues", "q"])
        .output()
        .unwrap();
    assert_eq!(answer(&search), (Some(0), results.clone()));
    assert_eq!(results[0]["mark"]["target"], LAST_ISSUE);
    assert_eq!(results[0]["repo_mark"]["target"], "o/r");
    assert_eq!(results[0], results[2]);
    assert_eq!(
        results[1],
        json!({"number": 2, "repository": {"nameWithOwner": "x/y"},
        "mark": null, "repo_mark": null, "extra": [1, 2]})
    );

    let (code, rows) = annotate(
        r#"[{"number":1,"url":"https://github.com/O/R/issues/1"}]"#,
        &["--repo", "o/r"],
    );
    assert_eq!(code, Some(0), "{rows}");
    assert_eq!(rows[0]["repo_mark"]["target"], "o/r");
    assert!(rows[0].get("repository").is_none());
    for input in ["", "{}", "[1", r#"[{"number":1}]"#] {
        let (code, error) = annotate(input, &[]);
        assert_eq!(code, Some(1), "{error}");
        assert!(error["error"].is_string());
    }
    for bad in [
        r#"{"number":0}"#,
        r#"{"number":1e400}"#,
        r#"{"number":2,"number":1}"#,
        r#"{"number":1,"repository":{"nameWithOwner":"x/y","nameWithOwner":"o/r"}}"#,
        r#"{"number":1,"url":"https://github.com/o/r/issues/2","url":"https://github.com/o/r/issues/1"}"#,
    ] {
        let input = format!(r#"[{{"number":1}},{bad}]"#);
        let (code, error) = annotate(&input, &["--repo", "o/r"]);
        assert_eq!(code, Some(1), "{input}: {error}");
        assert!(
            error["error"].as_str().unwrap().contains("row 2"),
            "{input}: {error}"
        );
    }
    assert_eq!(run(&db, &["marks"]), before);
}

#[test]
fn search_checks_issue_numbers_before_looking_up_marks() {
    let dir = temp_dir("search-range");
    let db = dir.join("state.db");
    let gh = stand_in_gh(&dir);
    mark_repo_and_last_issue(&db);
    let search = |number: Value| {
        let printed = json!([{"repository": {"nameWithOwner": "o/r"}, "number": number}]);
        std::fs::write(dir.join("out.json"), printed.to_string()).unwrap();
        answer(
            &command(&db)
                .env("CONTRIB_SCOUT_GH", &gh)
                .args(["search", "issues", "q"])
                .output()
                .unwrap(),
        )
    };
    let (code, results) = search(json!(i64::MAX));
    assert_eq!(code, Some(0));
    assert_eq!(results[0]["mark"]["target"], LAST_ISSUE);
    assert_eq!(results[0]["repo_mark"]["target"], "o/r");
    for number in [json!(-1), json!(0), json!(i64::MAX as u64 + 1)] {
        let (code, answer) = search(number);
        assert_eq!(code, Some(1), "{answer}");
        assert!(answer["error"].is_string());
    }
}

#[test]
fn search_keeps_label_values_and_checks_flags_before_calling_gh() {
    let dir = temp_dir("search-args");
    let db = dir.join("state.db");
    let gh = stand_in_gh(&dir);
    let search = |args: &[&str]| {
        command(&db)
            .env("CONTRIB_SCOUT_GH", &gh)
            .args(["search", "issues"])
            .args(args)
            .output()
            .unwrap()
    };
    std::fs::write(dir.join("out.json"), "[]").unwrap();
    for args in [
        &["--web=true", "q"][..],
        &["-w=1", "q"],
        &["-wL5", "q"],
        &["--milestone", "--label", "--web", "q"],
        &["--label", "--", "--web=True", "q"],
        &["--"],
        &["--only-unmarked", "--"],
    ] {
        let (code, answer) = answer(&search(args));
        assert_eq!(code, Some(1), "{args:?}: {answer}");
        assert!(!dir.join("args.txt").exists());
    }
    for args in [
        &["--label", "--help"][..],
        &["--label=--help"],
        &["--milestone", "--help"],
        &["-t", "--web"],
        &["--new-flag=--only-unmarked"],
        &["--label", "--web"],
        &["--label", "--only-unmarked", "q"],
        &["--label", "--json"],
        &["--label", "--", "q"],
        &["--web=false", "-w=0", "q"],
        &["--", "--web=true"],
        &["--", "--"],
    ] {
        assert_eq!(answer(&search(args)), (Some(0), json!([])), "{args:?}");
        assert_eq!(
            recorded(&dir, "args.txt"),
            format!(
                "search issues --json repository,number,state,title,labels,updatedAt,url {}",
                args.join(" ")
            )
        );
    }
}

#[test]
fn a_search_is_gh_search_with_the_marks_added() {
    let dir = temp_dir("search");
    let db = dir.join("state.db");
    let gh = stand_in_gh(&dir);
    let search = |args: &[&str]| {
        command(&db)
            .args(args)
            .env("CONTRIB_SCOUT_GH", &gh)
            // Whatever the agent's shell has set, the search goes to github.com.
            .env("GH_HOST", "ghe.example.com")
            .env("CLICOLOR_FORCE", "1")
            .env("GH_FORCE_TTY", "1")
            .output()
            .unwrap()
    };
    let (code, _) = run(
        &db,
        &[
            "--agent", "a", "mark", "o/r#2", "--status", "skip", "--note", "taken",
        ],
    );
    assert_eq!(code, Some(0));
    let printed = json!([
        {"number": 3, "repository": {"name": "r", "nameWithOwner": "o/r"}, "title": "three"},
        {"number": 2, "repository": {"name": "r", "nameWithOwner": "o/r"}, "title": "two"},
    ]);
    std::fs::write(dir.join("out.json"), printed.to_string()).unwrap();

    // gh gets exactly the agent's arguments, and the fields that name a result.
    let output = search(&[
        "search",
        "issues",
        "--limit",
        "5",
        "--json",
        "title",
        "--",
        "repo:o/r",
        "-label:bug",
    ]);
    let (code, results) = answer(&output);
    assert_eq!(code, Some(0), "{results}");
    assert_eq!(
        recorded(&dir, "args.txt"),
        "search issues --json repository,number --limit 5 --json title -- repo:o/r -label:bug"
    );
    assert_eq!(recorded(&dir, "env.txt"), "github.com []");
    // The answer is what gh printed, in its order, with the marks.
    assert_eq!(results[0]["mark"], Value::Null);
    assert_eq!(results[1]["mark"]["note"], "taken");
    let mut plain = results.clone();
    for result in plain.as_array_mut().unwrap() {
        let result = result.as_object_mut().unwrap();
        result.remove("mark");
        result.remove("repo_mark");
    }
    assert_eq!(plain, printed);
    assert!(output.stderr.is_empty(), "nothing was hidden");

    // --hide-marked stays here; the number left out goes to stderr.
    let output = search(&["search", "issues", "--hide-marked", "--repo", "o/r"]);
    let (code, results) = answer(&output);
    assert_eq!(code, Some(0), "{results}");
    assert_eq!(
        recorded(&dir, "args.txt"),
        "search issues --json repository,number,state,title,labels,updatedAt,url --repo o/r"
    );
    assert_eq!(results.as_array().unwrap().len(), 1);
    assert_eq!(results[0]["number"], 3);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "contrib-scout: --hide-marked left out 1 of 2 results"
    );

    // A log reader may have already closed stderr. The JSON consumer on stdout
    // still needs the same filtered rows and exit status.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = command(&db)
        .args(["search", "issues", "--hide-marked", "--repo", "o/r"])
        .env("CONTRIB_SCOUT_GH", &gh)
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(answer(&output).1, results);

    let output = search(&[
        "search",
        "issues",
        "--label",
        "--only-unmarked",
        "--hide-marked",
    ]);
    assert_eq!(answer(&output).1, results);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "contrib-scout: --hide-marked left out 1 of 2 results"
    );

    // --only-unmarked too. With both, it is the one that applied.
    let mark = ["--agent", "a", "mark", "o/r#3", "--status", "wip"];
    assert_eq!(run(&db, &mark).0, Some(0));
    for args in [
        &["search", "issues", "q", "--only-unmarked"][..],
        &["search", "issues", "q", "--only-unmarked", "--hide-marked"],
    ] {
        let output = search(args);
        assert_eq!(answer(&output), (Some(0), json!([])));
        assert_eq!(
            recorded(&dir, "args.txt"),
            "search issues --json repository,number,state,title,labels,updatedAt,url q"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "contrib-scout: --only-unmarked left out 2 of 2 results"
        );
    }

    // An error is reported as gh words it.
    std::fs::write(
        dir.join("fail.txt"),
        "unknown flag: --nope\n\nSearch for issues on GitHub.\n\nUSAGE\n  gh search issues [<query>] [flags]\n",
    )
    .unwrap();
    let (code, error) = answer(&search(&["search", "issues", "--nope"]));
    assert_eq!(code, Some(1));
    assert_eq!(error, json!({"error": "unknown flag: --nope"}));
}

/// `rounds` times: 24 processes, released together, each mark its own issue
/// in the database `make` returns. None may fail and no mark may be lost.
fn mark_together(name: &str, rounds: usize, make: impl Fn(&Path)) {
    const PROCESSES: usize = 24;
    for round in 0..rounds {
        let db = temp_dir(name).join("state.db");
        make(&db);
        let barrier = Arc::new(Barrier::new(PROCESSES));
        let handles: Vec<_> = (1..=PROCESSES)
            .map(|n| {
                let (db, barrier) = (db.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let mut command = command(&db);
                    command.args([
                        "--agent",
                        &format!("agent-{n}"),
                        "mark",
                        &format!("o/r#{n}"),
                        "--status",
                        "wip",
                    ]);
                    barrier.wait();
                    command.output().unwrap()
                })
            })
            .collect();
        for handle in handles {
            let output = handle.join().unwrap();
            let (code, answer) = answer(&output);
            assert_eq!(code, Some(0), "round {round}: {answer}");
        }
        let (_, marks) = run(&db, &["marks", "--repo", "o/r", "--status", "wip"]);
        assert_eq!(marks["total"], PROCESSES, "round {round}");
    }
}

#[test]
fn processes_that_start_together_on_a_new_file_all_succeed() {
    mark_together("together-new", 2, |_| {});
}

#[test]
fn processes_that_start_together_on_a_0_6_file_all_succeed() {
    mark_together("together-0-6", 2, |db| {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, fetched_at INTEGER NOT NULL);
             CREATE TABLE marks (repo TEXT NOT NULL, number INTEGER NOT NULL, status TEXT NOT NULL,
               note TEXT NOT NULL, tags TEXT NOT NULL DEFAULT '[]', agent TEXT NOT NULL,
               marked_at INTEGER NOT NULL, seen_at INTEGER, PRIMARY KEY (repo, number));
             PRAGMA user_version = 10;",
        )
        .unwrap();
    });
}

/// One saved mark for a later conditional update.
fn shortlist(name: &str, target: &str) -> (PathBuf, Value) {
    let db = temp_dir(name).join("state.db");
    let output = command(&db)
        .args(["--agent", "a", "mark", target, "--status", "shortlist"])
        .args(["--note", "check tests", "--tag", "offline"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let (code, read) = run(&db, &["marks", target]);
    assert_eq!(code, Some(0), "{read}");
    (db, read["marks"][0].clone())
}

#[test]
fn written_marks_guard_the_next_update_and_cleanup() {
    let db = temp_dir("written").join("state.db");
    let start = [
        "--agent",
        "a",
        "mark",
        "O/R#1",
        "--status",
        "wip",
        "--with-written",
    ];
    let (code, first) = run(&db, &start);
    assert_eq!(code, Some(0), "{first}");
    let saved = first["written"][0].to_string();
    let edit = ["--if-unchanged", &saved, "--note", "done"];
    let (code, next) = run(&db, &[&start[..], &edit].concat());
    assert_eq!(code, Some(0), "{next}");
    assert_eq!(next["replaced"], first["written"]);

    let file = db.with_file_name("update.json");
    let batch = json!([{
        "target":"o/r#1","status":"info","keep_details":true,"if_unchanged":next["written"][0]
    }]);
    std::fs::write(&file, batch.to_string()).unwrap();
    let path = file.to_str().unwrap();
    let update = ["--agent", "b", "mark", "--file", path, "--with-written"];
    let (code, last) = run(&db, &update);
    assert_eq!(code, Some(0), "{last}");
    assert_eq!(last["replaced"], next["written"]);

    let cleanup = |mark: &Value| {
        run(
            &db,
            &["unmark", "o/r#1", "--if-unchanged", &mark.to_string()],
        )
    };
    let (code, conflict) = cleanup(&next["written"][0]);
    assert_eq!(code, Some(1), "{conflict}");
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict["current"], last["written"][0]);
    assert_eq!(
        cleanup(&last["written"][0]),
        (Some(0), json!({"removed":last["written"]}))
    );
}

#[test]
fn tag_edits_do_not_create_a_missing_board() {
    let parent = temp_dir("absent-tag-edit").join("absent");
    let db = parent.join("state.db");
    for option in ["--add-tag", "--remove-tag"] {
        let (code, answer) = run(
            &db,
            &[
                "--agent",
                "a",
                "mark",
                "o/r#1",
                "--status",
                "wip",
                "--keep-details",
                option,
                "docs",
            ],
        );
        assert_eq!(code, Some(1), "{answer}");
        assert_eq!(answer["target"], "o/r#1");
        assert!(answer["error"]
            .as_str()
            .unwrap()
            .contains("unmarked target"));
        assert!(!parent.exists());
    }
}

#[test]
fn dot_git_claims_check_the_legacy_key_without_changing_either_target() {
    let (db, old) = shortlist("dot-git-claim", "o/r#12");
    let literal = "o/r.git#12";
    let mark = [
        "--agent",
        "a",
        "mark",
        literal,
        "--status",
        "wip",
        "--with-written",
    ];
    let claim = [&mark[..], &["--if-unmarked"]].concat();
    let (code, error) = run(&db, &claim);
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error["code"], "mark_conflict");
    assert_eq!(error["target"], literal);
    assert_eq!(error.get("current"), Some(&Value::Null));
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("0.9.0 key o/r#12"));

    let batch = json!([
        {"target":"o/other", "status":"wip"},
        {"target":literal, "status":"wip", "if_unmarked":true},
    ])
    .to_string();
    for options in [&[][..], &["--dry-run"]] {
        let (code, error) = mark_stdin_with(&db, &batch, options);
        assert_eq!(code, Some(1), "{error}");
        assert_eq!(error["entry"], 2);
        assert_eq!(error["target"], literal);
        assert_eq!(error["code"], "mark_conflict");
    }
    assert_eq!(run(&db, &["marks"]).1["marks"], json!([old]));

    // The alias check applies to the same issue number only.
    assert_eq!(
        run(
            &db,
            &[
                "--agent",
                "a",
                "mark",
                "o/r.git#13",
                "--status",
                "wip",
                "--if-unmarked"
            ]
        )
        .0,
        Some(0)
    );
    let (code, result) = run(&db, &mark);
    assert_eq!(code, Some(0), "{result}");
    let current = &result["written"][0];
    assert_eq!(current["target"], literal);
    assert_eq!(&run(&db, &claim).1["current"], current);
    assert_eq!(
        run(
            &db,
            &["unmark", literal, "--if-unchanged", &current.to_string()]
        )
        .0,
        Some(0)
    );
    assert_eq!(run(&db, &["marks", "o/r#12"]).1["marks"], json!([old]));
}

#[test]
fn a_batch_cannot_create_the_legacy_key_of_its_own_guarded_claim() {
    let db = temp_dir("dot-git-batch").join("state.db");
    let plain = json!({"target":"o/r", "status":"wip"});
    let claim = json!({"target":"o/r.git", "status":"wip", "if_unmarked":true});
    for (batch, entry) in [(json!([plain, claim]), 2), (json!([claim, plain]), 1)] {
        for options in [&[][..], &["--dry-run"]] {
            let (code, error) = mark_stdin_with(&db, &batch.to_string(), options);
            assert_eq!(code, Some(1), "{error}");
            assert_eq!(error["entry"], entry);
            assert_eq!(error["target"], "o/r.git");
            assert!(error["error"].as_str().unwrap().contains("0.9.0 key o/r"));
            assert!(!db.exists());
        }
    }
}

#[test]
fn a_failed_snapshot_guard_leaves_a_missing_board_absent() {
    let (source, saved) = shortlist("absent-snapshot", "o/r#1");
    let parent = source.with_file_name("absent");
    let db = parent.join("board.db");
    let saved_arg = saved.to_string();
    let mark = ["--agent", "b", "mark", "o/r#1", "--status", "wip"];
    for change in [&mark[..], &["unmark", "o/r#1"]] {
        let args = [change, &["--if-unchanged", &saved_arg]].concat();
        let (code, error) = run(&db, &args);
        assert_eq!(code, Some(1), "{error}");
        assert_eq!(error["code"], "mark_conflict");
        assert_eq!(error["target"], "o/r#1");
        assert_eq!(error.get("current"), Some(&Value::Null));
        assert!(!parent.exists());
    }

    let guarded = json!({"target":"o/r#1","status":"wip","if_unchanged":saved});
    let file = source.with_file_name("batch.json");
    std::fs::write(&file, json!([saved]).to_string()).unwrap();
    let (code, error) = run(&db, &["unmark", "--file", file.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error["code"], "mark_conflict");
    assert_eq!(error["entry"], 1);
    assert!(!parent.exists());

    let batch = |first: Value| {
        std::fs::write(&file, json!([first, guarded]).to_string()).unwrap();
        answer(
            &command(&db)
                .args(["--agent", "b", "mark", "--stdin"])
                .stdin(std::fs::File::open(&file).unwrap())
                .output()
                .unwrap(),
        )
    };
    let (code, error) = batch(json!({"target":"o/r","status":"wip","if_unmarked":true}));
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error["code"], "mark_conflict");
    assert_eq!(error["entry"], 2);
    assert!(!parent.exists());

    // An earlier invalid change still determines the error.
    let (code, error) = batch(json!({"target":"o/r","status":"info","keep_details":true}));
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error["entry"], 1);
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("--note is required"));
    assert!(!parent.exists());

    let first = [&mark[..], &["--if-unmarked"]].concat();
    assert_eq!(run(&db, &first).0, Some(0));
    assert!(db.is_file());
}

#[test]
fn snapshot_guards_do_not_enable_creation_on_sqlite_uris() {
    let (db, old) = shortlist("guarded-uri", "o/r#1");
    let mut saved = old;
    let change = |uri: &str, mark: &Value| {
        answer(
            &command(Path::new(uri))
                .current_dir(db.parent().unwrap())
                .args([
                    "--agent",
                    "b",
                    "mark",
                    "o/r#1",
                    "--status",
                    "wip",
                    "--with-written",
                    "--if-unchanged",
                    &mark.to_string(),
                ])
                .output()
                .unwrap(),
        )
    };
    for uri in ["file:state.db?mode=rw", "file:st%61te.db?%6dode=rwc"] {
        let (code, result) = change(uri, &saved);
        assert_eq!(code, Some(0), "{result}");
        saved = result["written"][0].clone();
    }
    for uri in [
        "file:state.db?mode=ro",
        "file:missing.db?mode=rwc",
        "file:missing.db?mode=rw",
        "file:missing.db?mode=memory&mode=rwc",
    ] {
        let (code, error) = change(uri, &saved);
        assert_eq!(code, Some(1), "{uri}: {error}");
        assert!(!db.with_file_name("missing.db").exists());
    }
    let (code, error) = change("file:missing.db?mode=memory", &saved);
    assert_eq!(code, Some(1), "{error}");
    assert_eq!(error["code"], "mark_conflict");
    assert!(!db.with_file_name("missing.db").exists());

    // An existing zero-byte file likewise stays uninitialized.
    let blank = db.with_file_name("blank.db");
    std::fs::File::create(&blank).unwrap();
    assert_eq!(change("file:blank.db", &saved).1["code"], "mark_conflict");
    assert_eq!(std::fs::metadata(blank).unwrap().len(), 0);
}

#[test]
fn if_unchanged_compares_details_even_in_the_same_second() {
    let (db, expected) = shortlist("same-second", "o/r#1");
    let read = || run(&db, &["marks", "o/r#1"]).1["marks"][0].clone();
    let update = ["--agent", "b", "mark", "O/R#1", "--status", "wip"];
    let edit = [&update[..], &["--keep-details", "--add-tag", "new"]].concat();

    // Change just the note, then just the tags relative to the saved mark.
    // Leave the timestamp untouched so the test cannot cross a second boundary.
    let other = rusqlite::Connection::open(&db).unwrap();
    for sql in [
        "UPDATE marks SET note = 'new'",
        r#"UPDATE marks SET note = 'check tests', tags = '["new"]'"#,
    ] {
        assert_eq!(other.execute(sql, []).unwrap(), 1);
        let current = read();
        assert_eq!(current["marked_at"], expected["marked_at"]);
        for change in [&update[..], &edit, &["unmark", "O/R#1"]] {
            let output = command(&db)
                .args(change)
                .args(["--if-unchanged", &expected.to_string()])
                .output()
                .unwrap();
            assert_eq!(
                answer(&output),
                (
                    Some(1),
                    json!({
                        "error": "--if-unchanged: the mark changed or was removed",
                        "code": "mark_conflict",
                        "target": "o/r#1",
                        "current": current
                    })
                )
            );
            assert_eq!(read(), current);
        }
    }

    // Without the check, anyone can still replace the mark.
    let current = read();
    let (code, out) = run(&db, &update);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out["replaced"], json!([current]));
}

#[test]
fn if_unchanged_reports_a_deleted_mark_before_checking_kept_details() {
    let (db, expected) = shortlist("deleted", "o/r");
    assert_eq!(run(&db, &["unmark", "o/r"]).0, Some(0));
    let keep = [
        "--agent",
        "b",
        "mark",
        "o/r",
        "--status",
        "info",
        "--keep-details",
    ];
    let edit = [&keep[..], &["--remove-tag", "offline"]].concat();
    for change in [&keep[..], &edit, &["unmark", "o/r"]] {
        let output = command(&db)
            .args(change)
            .args(["--if-unchanged", &expected.to_string()])
            .output()
            .unwrap();
        let (code, conflict) = answer(&output);
        assert_eq!(code, Some(1), "{conflict}");
        assert_eq!(
            conflict,
            json!({
                "error": "--if-unchanged: the mark changed or was removed",
                "code": "mark_conflict", "target": "o/r", "current": null
            })
        );
        assert_eq!(run(&db, &["marks", "o/r"]).1["unmarked"], json!(["o/r"]));
    }
}

#[test]
fn a_changed_mark_stops_the_whole_file() {
    let (db, first) = shortlist("stale-entry", "o/r#1");
    let other = rusqlite::Connection::open(&db).unwrap();
    let copy = "INSERT INTO marks SELECT repo, 2, status, note, tags, agent, marked_at FROM marks";
    other.execute(copy, []).unwrap();
    let second = &run(&db, &["marks", "o/r#2"]).1["marks"][0];
    let snapshots = db.with_file_name("snapshots.json");
    std::fs::write(&snapshots, json!([first, second]).to_string()).unwrap();
    let remove = ["unmark", "--file", snapshots.to_str().unwrap()];
    let file = db.with_file_name("marks.json");
    let entries = json!([
        {"target":"o/r#1","status":"wip","if_unchanged":first},
        {"target":"O/R#2","status":"info","note":"done","if_unchanged":second}
    ]);
    std::fs::write(&file, entries.to_string()).unwrap();
    let batch = ["--agent", "a", "mark", "--file", file.to_str().unwrap()];
    let (code, preview) = run(&db, &[&batch[..], &["--dry-run"]].concat());
    assert_eq!(code, Some(0), "{preview}");
    assert_eq!(preview["preview"][1]["previous"], *second);
    // The first three in the second of the mark that was read, the fourth with only another time.
    for sql in [
        "UPDATE marks SET note = 'new' WHERE number = 2",
        r#"UPDATE marks SET note = 'check tests', tags = '["new"]' WHERE number = 2"#,
        r#"UPDATE marks SET status = 'wip', agent = 'b', tags = '["offline"]' WHERE number = 2"#,
        "UPDATE marks SET status = 'shortlist', agent = 'a', marked_at = marked_at - 1 WHERE number = 2",
        "DELETE FROM marks WHERE number = 2",
    ] {
        assert_eq!(other.execute(sql, []).unwrap(), 1);
        let (_, before) = run(&db, &["marks", "o/r#1", "o/r#2"]);
        assert_eq!(before["marks"][0], first);
        assert_eq!(
            run(&db, &[&batch[..], &["--with-written"]].concat()),
            (
                Some(1),
                json!({
                    "error": "entry 2 (o/r#2): if_unchanged: the mark changed or was removed",
                    "code": "mark_conflict",
                    "entry": 2, "target": "o/r#2",
                    "current": before["marks"][1]
                })
            )
        );
        assert_eq!(run(&db, &["marks", "o/r#1", "o/r#2"]).1, before);

        let (code, conflict) = run(&db, &remove);
        assert_eq!(code, Some(1), "{conflict}");
        assert_eq!(conflict["code"], "mark_conflict");
        assert_eq!(conflict["entry"], 2);
        assert_eq!(conflict["target"], "o/r#2");
        assert_eq!(conflict.get("current"), Some(&before["marks"][1]));
        assert!(conflict.get("removed").is_none());
        assert_eq!(run(&db, &["marks", "o/r#1", "o/r#2"]).1, before);
    }
}

fn mark_stdin(db: &Path, text: &str) -> (Option<i32>, Value) {
    mark_stdin_with(db, text, &[])
}

fn mark_stdin_with(db: &Path, text: &str, options: &[&str]) -> (Option<i32>, Value) {
    let input = db.with_file_name("input.json");
    std::fs::write(&input, text).unwrap();
    let output = command(db)
        .args(["--agent", "a", "mark", "--stdin"])
        .args(options)
        .stdin(std::fs::File::open(input).unwrap())
        .output()
        .unwrap();
    answer(&output)
}

#[test]
fn stdin_previews_and_writes_the_same_guarded_change() {
    let (db, old) = shortlist("stdin-preview", "o/r#1");
    let batch = json!([{
        "target":"O/R#1","status":"info","keep_details":true,"if_unchanged":old
    }])
    .to_string();
    let send = |option| mark_stdin_with(&db, &batch, &[option]);
    assert_eq!(
        send("--dry-run"),
        (
            Some(0),
            json!({"preview":[{
                "entry":1,"target":"o/r#1","previous":old,
                "proposed":{"status":"info","note":"check tests","tags":["offline"],"agent":"a"}
            }]})
        )
    );
    let (code, out) = send("--with-written");
    assert_eq!(code, Some(0), "{out}");
    let current = &out["written"][0];
    assert_eq!(current["status"], "info");
    assert_eq!(out["written"], run(&db, &["marks"]).1["marks"]);
    for option in ["--dry-run", "--with-written"] {
        assert_eq!(
            send(option),
            (
                Some(1),
                json!({
                    "error":"stdin: entry 1 (o/r#1): if_unchanged: the mark changed or was removed",
                    "code":"mark_conflict","entry":1,"target":"o/r#1","current":current
                })
            )
        );
    }
}

#[test]
fn stdin_accepts_one_guarded_entry_with_or_without_a_bom() {
    for prefix in ["", "\u{feff}"] {
        let (db, old) = shortlist("batch-stdin", "o/r#1");
        let note = r#"检查 "tests""#;
        let batch = json!([{
            "target":"O/R#1","status":"info","note":note,"tags":["中文"],"if_unchanged":old
        }]);
        assert_eq!(
            mark_stdin(&db, &format!("{prefix}{batch}\n")),
            (
                Some(0),
                json!({"agent":"a","marked":["o/r#1"],"replaced":[old]})
            )
        );
        let after = run(&db, &["marks"]).1;
        assert_eq!(after["marks"][0]["note"], note);
        assert_eq!(after["marks"][0]["tags"], json!(["中文"]));
    }
}

#[test]
fn sqlite_uri_directories_are_left_to_sqlite() {
    let dir = temp_dir("uri-%41#directories");
    let db = dir.join("boards/state.db");
    let mark = ["--agent", "a", "mark", "o/r", "--status", "wip"];
    // Plain paths still create their parents.
    assert_eq!(run(&db, &mark).0, Some(0));
    let invoke = |uri: &str, args: &[&str]| {
        answer(
            &command(Path::new(uri))
                .current_dir(&dir)
                .args(args)
                .output()
                .unwrap(),
        )
    };
    let relative = "file:./boards/state.db?mode=rw";
    let (code, out) = invoke(relative, &["marks"]);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out["marks"][0]["target"], "o/r");

    let path = db
        .to_str()
        .unwrap()
        .replace('\\', "/")
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    let absolute = format!("file:/{}?mode=rw", path.trim_start_matches('/'));
    let (code, out) = invoke(&absolute, &["unmark", "o/r"]);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(out["removed"][0]["target"], "o/r");
    assert_eq!(run(&db, &["marks"]).1["total"], 0);

    let (code, out) = invoke("file:boards/missing.db?mode=rw", &["marks"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out["error"].as_str().unwrap().contains("opening"));
    assert!(!dir.join("boards/missing.db").exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn dry_run_reads_the_same_sqlite_uri_as_a_write() {
    let (db, old) = shortlist("preview-uri", "o/r#1");
    let file = db.with_file_name("batch.json");
    std::fs::write(&file, r#"[{"target":"o/r#1","status":"wip"}]"#).unwrap();
    let preview = |uri: &str| {
        let output = command(Path::new(uri))
            .current_dir(db.parent().unwrap())
            .args(["--agent", "b", "mark", "--file", "batch.json", "--dry-run"])
            .output()
            .unwrap();
        answer(&output)
    };
    for uri in [
        "file:state.db",
        "file:state.db?mode=ro",
        "file:state.db?mode=rw&cache=private",
        "file:state.db?%6dode=r%77c",
        "file:st%61te.db?cache=private&mode=rwc#fragment",
    ] {
        let (code, out) = preview(uri);
        assert_eq!(code, Some(0), "{uri}: {out}");
        assert_eq!(out["preview"][0]["previous"], old);
    }
    for uri in [
        "file:state.db?mode=rwx",
        "file:state.db?mode=rwc&cache=bad",
        "file:state.db?mode=ro&mode=rw",
        "file:state.db?%6dode=ro&mode=rw",
        "file:missing.db?mode=rwc",
        "file:missing.db?mode=rw&mode=memory&mode=rwc",
        "file:missing.db?mode=memory&mode=rwc%00",
    ] {
        let (code, out) = preview(uri);
        assert_eq!(code, Some(1), "{uri}: {out}");
        assert!(out["error"].is_string());
    }
    assert!(!db.with_file_name("missing.db").exists());
    assert_eq!(run(&db, &["marks"]).1["marks"][0], old);
}

#[test]
fn a_dash_is_still_a_file_name() {
    let dir = temp_dir("dash");
    std::fs::write(dir.join("-"), r#"[{"target":"o/r","status":"wip"}]"#).unwrap();
    let output = command(&dir.join("state.db"))
        .current_dir(dir)
        .args(["--agent", "b", "mark", "--file", "-"])
        .output()
        .unwrap();
    assert_eq!(
        answer(&output),
        (Some(0), json!({"agent":"b","marked":["o/r"],"replaced":[]}))
    );
}

#[test]
fn stdin_is_read_to_the_end_before_opening_the_board() {
    let db = temp_dir("trailing").join("state.db");
    let (code, error) = mark_stdin(&db, r#"[{"target":"o/r","status":"wip"}] trailing"#);
    assert_eq!(code, Some(1), "{error}");
    assert!(error["error"].as_str().unwrap().contains("stdin"));
    assert!(!db.exists());
}

#[test]
fn stdin_identifies_the_failed_entry_and_leaves_no_partial_writes() {
    let (db, old) = shortlist("bad-stdin", "o/r#2");
    assert_eq!(run(&db, &["unmark", "o/r#2"]).0, Some(0));
    let refused = |text: &str| {
        let (code, error) = mark_stdin(&db, text);
        assert_eq!(code, Some(1), "{error}");
        assert!(
            error["error"].as_str().unwrap().contains("stdin"),
            "{error}"
        );
        assert_eq!(run(&db, &["marks"]).1["total"], 0);
        error
    };
    for text in ["", "[", "[]", "{}"] {
        refused(text);
    }
    let first = json!({"target":"o/r#1","status":"wip","if_unmarked":true});
    for (bad, target) in [
        (json!({"target":"bad","status":"wip"}), None),
        (json!({"target":"O/R#2","status":42}), Some("o/r#2")),
        (
            json!({"target":"O/R#1","status":"info","note":"x"}),
            Some("o/r#1"),
        ),
    ] {
        let error = refused(&json!([first, bad]).to_string());
        assert_eq!(error["entry"], 2);
        assert_eq!(error.get("target"), target.map(Value::from).as_ref());
    }
    // The missing mark conflicts before the kept note is checked for info.
    let entries = json!([first, {
        "target":"O/R#2","status":"info","keep_details":true,"if_unchanged":old
    }]);
    let conflict = refused(&entries.to_string());
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict["entry"], 2);
    assert_eq!(conflict["target"], "o/r#2");
    assert_eq!(conflict.get("current"), Some(&Value::Null));
}

/// What each agent gets when all of them start while another
/// connection holds the write lock, and `sql` is committed before they get it.
/// A check made before taking the lock would miss both `sql` and each other.
fn behind_a_writer<const N: usize>(
    db: &Path,
    sql: &str,
    changes: [(&str, &[&str]); N],
) -> [(Option<i32>, Value); N] {
    let writer = rusqlite::Connection::open(db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let waiting = changes.map(|(agent, change)| {
        let mut cmd = command(db);
        cmd.args(["--agent", agent]).args(change);
        cmd.stdout(std::process::Stdio::piped()).spawn().unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    writer.execute_batch(sql).unwrap();
    writer.execute_batch("COMMIT").unwrap();
    waiting.map(|child| answer(&child.wait_with_output().unwrap()))
}

/// Two agents at once: the answers of the one that succeeds and of the one
/// that is refused.
fn compete(db: &Path, [b, c]: [&[&str]; 2]) -> (Value, Value) {
    let mut results = behind_a_writer(db, "", [("b", b), ("c", c)]);
    results.sort_by_key(|(code, _)| *code);
    let [(ok, written), (failed, conflict)] = results;
    assert_eq!((ok, failed), (Some(0), Some(1)), "{written} {conflict}");
    assert!(matches!(written["agent"].as_str(), Some("b" | "c")));
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict["current"]["agent"], written["agent"]);
    let target = conflict["target"].as_str().unwrap();
    assert_eq!(
        conflict["current"],
        run(db, &["marks", target]).1["marks"][0]
    );
    (written, conflict)
}

#[test]
fn if_unchanged_allows_only_one_writer_to_replace_the_same_mark() {
    let (db, expected) = shortlist("competing", "o/r");
    let saved = expected.to_string();
    let write = ["mark", "o/r", "--status", "wip", "--if-unchanged", &saved];
    let (written, _) = compete(&db, [&write, &write]);
    assert_eq!(written["replaced"], json!([expected]));
    assert_eq!(written["marked"], json!(["o/r"]));
}

#[test]
fn if_unmarked_allows_only_one_writer_to_make_the_first_mark() {
    // The mark on the repository is not a mark on its issue.
    let (db, _) = shortlist("first", "o/r");
    let write = ["mark", "o/r#1", "--status", "wip", "--if-unmarked"];
    let (written, conflict) = compete(&db, [&write, &write]);
    assert_eq!(
        written,
        json!({
            "marked":["o/r#1"], "agent":written["agent"], "status":"wip",
            "note":"", "tags":[], "replaced":[]
        })
    );
    assert_eq!(conflict["error"], "--if-unmarked: the target has a mark");
    assert!(conflict.get("entry").is_none());
}

#[test]
fn competing_batches_roll_back_the_losers_other_change() {
    let (db, first) = shortlist("first-batch", "o/r#1");
    let policy = [
        "--agent", "a", "mark", "o/r", "--status", "skip", "--note", "policy",
    ];
    assert_eq!(run(&db, &policy).0, Some(0));
    let seed = [
        "--agent", "a", "mark", "o/r#2", "--status", "wip", "--note", "two",
    ];
    assert_eq!(run(&db, &seed).0, Some(0));
    let read = |target| run(&db, &["marks", target]).1["marks"][0].clone();
    let second = read("o/r#2");
    let batch = |name: &str, old: &Value, shared: &str| {
        let file = db.with_file_name(name);
        let entries = json!([
            {"target":old["target"],"status":"info","keep_details":true,"if_unchanged":old},
            {"target":shared,"status":"wip","if_unmarked":true}
        ]);
        std::fs::write(&file, entries.to_string()).unwrap();
        file
    };
    let b = batch("b.json", &first, "o/r#3");
    let c = batch("c.json", &second, "https://github.com/O/R/pull/3");
    let (written, conflict) = compete(
        &db,
        [
            &["mark", "--file", b.to_str().unwrap()],
            &["mark", "--file", c.to_str().unwrap()],
        ],
    );
    assert_eq!(conflict["entry"], 2);
    assert_eq!(conflict["target"], "o/r#3");
    let (won, lost) = if written["agent"] == "b" {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(read(lost["target"].as_str().unwrap()), lost);
    assert_eq!(written["replaced"], json!([won]));
    let kept = read(won["target"].as_str().unwrap());
    assert_eq!(kept["agent"], written["agent"]);
    assert_eq!(kept["note"], won["note"]);
    assert_eq!(kept["tags"], won["tags"]);
}

#[test]
fn if_unmarked_leaves_any_mark_alone_even_the_writers_own() {
    let (db, _) = shortlist("marked", "o/r#1");
    for status in ["shortlist", "info", "skip", "wip"] {
        let mark = ["--agent", "a", "mark", "--note", "x", "--status", status];
        assert_eq!(run(&db, &[&mark[..], &["o/r#1"]].concat()).0, Some(0));
        let current = &run(&db, &["marks"]).1["marks"][0];
        let batch = json!([{"target":"O/R#1","status":"wip","if_unmarked":true}]);
        let (code, conflict) = mark_stdin(&db, &batch.to_string());
        assert_eq!(code, Some(1), "{conflict}");
        assert_eq!(conflict["entry"], 1);
        assert_eq!(&conflict["current"], current);
        for target in ["O/R#1", "https://github.com/o/r/issues/1#issuecomment-2"] {
            let (code, conflict) = run(&db, &[&mark[..], &[target, "--if-unmarked"]].concat());
            assert_eq!(code, Some(1), "{conflict}");
            assert_eq!(conflict["code"], "mark_conflict");
            assert_eq!(&conflict["current"], current);
        }
        assert_eq!(&run(&db, &["marks"]).1["marks"][0], current);
    }
}

#[test]
fn unmark_file_checks_the_second_mark_under_the_write_lock() {
    let (db, first) = shortlist("late-removal", "o/r#1");
    let other = rusqlite::Connection::open(&db).unwrap();
    let copy = "INSERT INTO marks SELECT repo, 2, status, note, tags, agent, marked_at FROM marks";
    other.execute(copy, []).unwrap();
    let file = db.with_file_name("snapshots.json");
    std::fs::write(&file, run(&db, &["marks"]).1["marks"].to_string()).unwrap();
    let unmark = ["unmark", "--file", file.to_str().unwrap()];
    let sql = "UPDATE marks SET note = 'new' WHERE number = 2";
    let [(code, conflict)] = behind_a_writer(&db, sql, [("b", &unmark)]);
    assert_eq!(code, Some(1), "{conflict}");
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict["entry"], 2);
    assert_eq!(conflict["target"], "o/r#2");
    assert_eq!(conflict["current"]["note"], "new");
    let after = run(&db, &["marks"]).1;
    assert_eq!(after["marks"], json!([first, conflict["current"]]));
}

#[test]
fn positional_unmark_accepts_the_exact_keys_returned_by_mark() {
    let db = temp_dir("positional-keys").join("board.db");
    let (code, written) = run(
        &db,
        &[
            "--agent",
            "a",
            "mark",
            "o/r",
            "o/r#1",
            "o/r.GIT",
            "o/r.GIT#1",
            "--status",
            "wip",
        ],
    );
    assert_eq!(code, Some(0), "{written}");
    let keys = &written["marked"];
    assert_eq!(keys, &json!(["o/r", "o/r#1", "o/r.git", "o/r.git#1"]));
    for i in [2, 3] {
        let (code, out) = run(&db, &["unmark", keys[i].as_str().unwrap()]);
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(out["removed"][0]["target"], keys[i]);
    }
    let remaining = run(&db, &["marks"]).1;
    assert_eq!(remaining["total"], 2);
    assert_eq!(remaining["marks"][0]["target"], "o/r");
    assert_eq!(remaining["marks"][1]["target"], "o/r#1");
}

#[test]
fn unmark_file_uses_stored_keys_even_when_they_look_like_clone_paths() {
    let (db, keep) = shortlist("saved-keys", "o/r#1");
    let targets = [
        "o/r.GIT#1",
        "o/r.git.git#2",
        "o/r.GIT",
        "www.www.www.o/r",
        "o/r.git#2",
        "www.o/r",
    ];
    let (code, written) = run(
        &db,
        &[
            &["--agent", "a", "mark"][..],
            &targets,
            &["--status", "wip"],
        ]
        .concat(),
    );
    assert_eq!(code, Some(0), "{written}");
    assert_eq!(
        written["marked"],
        json!([
            "o/r.git#1",
            "o/r.git.git#2",
            "o/r.git",
            "www.www.www.o/r",
            "o/r.git#2",
            "www.o/r"
        ])
    );
    let saved = &run(&db, &[&["marks"][..], &targets].concat()).1["marks"];
    assert_eq!(saved.as_array().unwrap().len(), targets.len());
    let file = db.with_file_name("snapshots.json");
    std::fs::write(&file, saved.to_string()).unwrap();
    let removed = run(&db, &["unmark", "--file", file.to_str().unwrap()]);
    assert_eq!(removed, (Some(0), json!({"removed": saved})));
    assert_eq!(run(&db, &["marks"]).1["marks"], json!([keep]));
}

#[test]
fn unmark_file_removes_only_the_saved_marks_in_input_order() {
    let (db, unrelated) = shortlist("unmark-file", "o/r#2");
    let output = command(&db)
        .args(["--agent", "a", "mark", "o/r", "o/r#1", "--status", "info"])
        .args(["--note", r#"检查 "测试""#, "--tag", "offline"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let mut saved = run(&db, &["marks", "o/r", "o/r#1"]).1;
    let marks = saved["marks"].as_array_mut().unwrap();
    assert_eq!(marks.len(), 2);
    marks.reverse();
    let file = db.with_file_name("snapshots.json");
    std::fs::write(&file, format!("\u{feff}{}", saved["marks"])).unwrap();
    let removed = run(&db, &["unmark", "--file", file.to_str().unwrap()]);
    assert_eq!(removed, (Some(0), json!({"removed": saved["marks"]})));
    assert_eq!(run(&db, &["marks"]).1["marks"], json!([unrelated]));
}

#[test]
fn unmark_if_unchanged_keeps_a_change_made_just_before_it() {
    let (db, before) = shortlist("late-change", "o/r#1");
    let sql = "UPDATE marks SET note = 'new'";
    let unmark = ["unmark", "o/r#1", "--if-unchanged", &before.to_string()];
    let [(code, conflict)] = behind_a_writer(&db, sql, [("b", &unmark)]);
    assert_eq!(code, Some(1), "{conflict}");
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict["current"]["note"], "new");
    assert_eq!(conflict["current"], run(&db, &["marks"]).1["marks"][0]);
}

#[test]
fn unmark_if_unchanged_removes_the_mark_it_was_given() {
    for stdin in [false, true] {
        let (db, before) = shortlist("unmark", "o/r#1");
        let mut cmd = command(&db);
        cmd.args(["unmark", "O/R#1", "--if-unchanged"]);
        if stdin {
            let input = db.with_file_name("before.json");
            std::fs::write(&input, before.to_string()).unwrap();
            cmd.arg("-").stdin(std::fs::File::open(input).unwrap());
        } else {
            cmd.arg(before.to_string());
        }
        let removed = answer(&cmd.output().unwrap());
        assert_eq!(removed, (Some(0), json!({ "removed": [before] })));
        assert_eq!(run(&db, &["marks"]).1["total"], 0);
    }
}

/// The lines of the PowerShell example in a document.
fn powershell_example(document: &str) -> Vec<&str> {
    let lines = document.lines().skip_while(|line| *line != "```powershell");
    lines.skip(1).take_while(|line| *line != "```").collect()
}

/// Run a script that finds this build on its PATH. None if this PowerShell is not installed.
fn powershell(shell: &str, dir: &Path, script: &str) -> Option<Output> {
    let program = Path::new(env!("CARGO_BIN_EXE_contrib-scout"));
    let mut path = vec![program.parent().unwrap().to_owned()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    // An example may write below ~, which is not the home of whoever runs the test.
    let script = format!("(Get-PSProvider FileSystem).Home = \"$PWD\"\n{script}");
    let output = Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .current_dir(dir)
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("CONTRIB_SCOUT_DB", dir.join("state.db"))
        .env("CONTRIB_SCOUT_AGENT", "b")
        .output();
    match output {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        output => Some(output.unwrap()),
    }
}

/// The JSON values that a script without errors printed.
fn printed(output: &Output) -> Vec<Value> {
    assert!(output.stderr.is_empty(), "{output:?}");
    let values = serde_json::Deserializer::from_slice(&output.stdout).into_iter();
    values.map(|value| value.expect("JSON")).collect()
}

#[path = "cli/documentation.rs"]
mod documentation;

/// PowerShell 7 makes a date of a note that looks like one, unless told not to.
#[test]
fn if_unchanged_accepts_an_unchanged_mark_from_the_powershell_examples() {
    use std::io::Write;
    let shells: &[&str] = if cfg!(windows) {
        &["powershell", "pwsh"]
    } else {
        &["pwsh"]
    };
    for shell in shells {
        let version = "$PSVersionTable.PSVersion.ToString()";
        let version = powershell(shell, &temp_dir("version"), version);
        // Straight to stderr: the test harness hides what eprintln! prints in a passing test.
        let log = match &version {
            Some(version) => format!(
                "the PowerShell examples run in {shell} {}\n",
                String::from_utf8_lossy(&version.stdout).trim()
            ),
            None => format!("SKIPPED the PowerShell examples in {shell}: not installed\n"),
        };
        std::io::stderr().write_all(log.as_bytes()).unwrap();
        if version.is_none() {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "{log}");
            continue;
        }
        for (document, target) in [
            (include_str!("../../../README.md"), "owner/repo#12"),
            (
                include_str!("../../../skills/contrib-scout/SKILL.md"),
                "o/r#12",
            ),
        ] {
            let example = powershell_example(document);
            let (write, read) = example.split_last().unwrap();
            let dir = temp_dir("powershell");
            let db = dir.join("state.db");
            let saved = || run(&db, &["marks", target]).1["marks"][0].clone();

            // A missing mark stops the example.
            let stopped = powershell(shell, &dir, &example.join("\n")).unwrap();
            let error = String::from_utf8_lossy(&stopped.stderr);
            assert!(error.contains("No mark to compare."), "{stopped:?}");
            assert_eq!(saved(), Value::Null);

            // No time zone has this offset. The tags hold what a pipe could change.
            let note = "2026-12-24T02:00:00+03:17";
            let mark = ["--agent", "a", "mark", target, "--status", "info"];
            let details = ["--note", note, "--tag", "待测试", "--tag", "\"it's\""];
            assert_eq!(run(&db, &[&mark[..], &details].concat()).0, Some(0));
            let before = saved();
            let printed_values = printed(&powershell(shell, &dir, &example.join("\n")).unwrap());
            let updated = printed_values.last().unwrap();
            assert_eq!(updated["replaced"], json!([before]), "{updated}");
            let after = saved();
            assert_eq!(after["status"], "wip");
            assert_eq!(after["note"], note);
            assert_eq!(after["tags"], before["tags"]);
            // The skill also shows the mark to review, and keeps it in a file.
            if target == "o/r#12" {
                assert_eq!(printed_values[0], before);
                assert!(dir.join("agent-7.json").exists());

                // The second example pipes one reviewed entry, including its saved mark.
                let batch = powershell_example(document.split_once(write).unwrap().1);
                let entry = "$entries = @{ target = 'O/R#12'; status = 'info'; note = '检查 \"tests\"'; if_unchanged = $read.marks[0] }";
                let script = format!("{}\n{entry}\n{}", read.join("\n"), batch.join("\n"));
                let values = printed(&powershell(shell, &dir, &script).unwrap());
                assert_eq!(values.last().unwrap()["replaced"], json!([after]));
                assert_eq!(saved()["note"], "检查 \"tests\"");
            }

            // The same moment written another way is another note.
            let edit = format!(
                "$null = contrib-scout mark {target} --status wip --note '2026-12-23T22:43:00Z'"
            );
            let script = format!("{}\n{edit}\n{write}", read.join("\n"));
            let values = printed(&powershell(shell, &dir, &script).unwrap());
            let conflict = values.last().unwrap();
            assert_eq!(conflict["code"], "mark_conflict", "{conflict}");
            assert_eq!(conflict["current"]["note"], "2026-12-23T22:43:00Z");
            assert_eq!(conflict["current"], saved());
        }
    }
}

#[test]
fn if_unchanged_can_keep_details_from_a_mark_passed_on_stdin() {
    let (db, before) = shortlist("stdin", "o/r#1");
    let input = db.with_file_name("before.json");
    std::fs::write(&input, before.to_string()).unwrap();
    let output = command(&db)
        .args(["--agent", "b", "mark", "O/R#1", "--status", "info"])
        .args(["--keep-details", "--if-unchanged", "-"])
        .stdin(std::fs::File::open(input).unwrap())
        .output()
        .unwrap();
    let (code, out) = answer(&output);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        out,
        json!({
            "marked":["o/r#1"], "agent":"b", "status":"info", "replaced":[before]
        })
    );
    let after = run(&db, &["marks", "o/r#1"]).1;
    assert_eq!(after["marks"][0]["note"], "check tests");
    assert_eq!(after["marks"][0]["tags"], json!(["offline"]));
}
