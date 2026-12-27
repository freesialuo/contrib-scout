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
