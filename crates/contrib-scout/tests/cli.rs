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
fn if_unchanged_compares_details_even_in_the_same_second() {
    let (db, expected) = shortlist("same-second", "o/r#1");
    let read = || run(&db, &["marks", "o/r#1"]).1["marks"][0].clone();
    let update = ["--agent", "b", "mark", "O/R#1", "--status", "wip"];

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
        let output = command(&db)
            .args(update)
            .args(["--if-unchanged", &expected.to_string()])
            .output()
            .unwrap();
        let (code, conflict) = answer(&output);
        assert_eq!(code, Some(1), "{conflict}");
        assert_eq!(conflict["code"], "mark_conflict");
        assert!(conflict["error"]
            .as_str()
            .unwrap()
            .contains("--if-unchanged"));
        assert_eq!(conflict["current"], current);
        assert_eq!(read(), current);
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
    let output = command(&db)
        .args(["--agent", "b", "mark", "o/r", "--status", "info"])
        .args(["--keep-details", "--if-unchanged", &expected.to_string()])
        .output()
        .unwrap();
    let (code, conflict) = answer(&output);
    assert_eq!(code, Some(1), "{conflict}");
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict.get("current"), Some(&Value::Null));
    assert_eq!(run(&db, &["marks", "o/r"]).1["unmarked"], json!(["o/r"]));
}

#[test]
fn if_unchanged_allows_only_one_writer_to_replace_the_same_mark() {
    let (db, expected) = shortlist("competing", "o/r");
    let barrier = Barrier::new(2);
    let write = |agent: &str| {
        let mut cmd = command(&db);
        cmd.args(["--agent", agent, "mark", "o/r", "--status", "wip"])
            .args(["--if-unchanged", &expected.to_string()]);
        barrier.wait();
        answer(&cmd.output().unwrap())
    };
    let mut results = std::thread::scope(|s| {
        let first = s.spawn(|| write("b"));
        [write("c"), first.join().unwrap()]
    });
    results.sort_by_key(|(code, _)| *code);
    let [(ok, written), (failed, conflict)] = results;
    assert_eq!((ok, failed), (Some(0), Some(1)), "{written} {conflict}");
    assert_eq!(written["replaced"], json!([expected]));
    assert_eq!(written["marked"], json!(["o/r"]));
    assert!(matches!(written["agent"].as_str(), Some("b" | "c")));
    assert_eq!(conflict["code"], "mark_conflict");
    assert_eq!(conflict["current"]["agent"], written["agent"]);
    assert_eq!(
        conflict["current"],
        run(&db, &["marks", "o/r"]).1["marks"][0]
    );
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
