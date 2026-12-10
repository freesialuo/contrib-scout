//! The built command's exit codes, as the npm smoke test in CI reads them.

use std::process::{Command, Output};

fn run(args: &[&str]) -> (Option<i32>, serde_json::Value) {
    let db = std::env::temp_dir().join(format!("contrib-scout-cli-{}.db", std::process::id()));
    let Output { status, stdout, .. } = Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
        .args(args)
        .env("CONTRIB_SCOUT_DB", &db)
        .env_remove("CONTRIB_SCOUT_AGENT")
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&db);
    let text = String::from_utf8(stdout).unwrap();
    (status.code(), serde_json::from_str(&text).expect(&text))
}

#[test]
fn a_command_line_it_cannot_read_exits_2_and_a_refused_call_exits_1() {
    let (code, answer) = run(&["unknown-command"]);
    assert_eq!(code, Some(2), "{answer}");
    let message = answer["error"].as_str().unwrap();
    assert!(message.contains("unknown-command"), "{message}");

    // Read, then refused: marking needs an agent name.
    let (code, answer) = run(&["mark", "o/r", "--status", "skip", "--note", "x"]);
    assert_eq!(code, Some(1), "{answer}");
    assert!(answer["error"]
        .as_str()
        .unwrap()
        .contains("CONTRIB_SCOUT_AGENT"));
}
