//! Exercise the real gh subprocess boundary with a stand-in executable.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn force_color_is_cleared_and_successful_non_json_is_explained() {
    let dir = std::env::temp_dir().join(format!("contrib-scout-gh-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let program = dir.join("gh");
    fs::write(
        &program,
        r#"#!/bin/sh
set -eu
[ "${CLICOLOR_FORCE+x}" != x ]
[ "$CLICOLOR" = 0 ] && [ "$NO_COLOR" = 1 ] && [ "$GH_PROMPT_DISABLED" = 1 ] && [ "$GH_PAGER" = cat ] || exit 2
printf '\033not-json'
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    for (args, path) in [
        (vec!["search", "repos", "example"], "search/repositories"),
        (vec!["issues", "o/r"], "graphql"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
            .args(args)
            .env("CONTRIB_SCOUT_DB", dir.join("state.db"))
            .env("CONTRIB_SCOUT_GH", &program)
            .env("CLICOLOR_FORCE", "1")
            .env("CLICOLOR", "1")
            .env("GH_PAGER", "unexpected")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let message = json["error"].as_str().unwrap();
        assert!(
            message.contains(&format!(
                "gh api {path}: gh succeeded but its output is not JSON"
            )),
            "{message}"
        );
        assert!(message.contains(r"\u{1b}not-json"), "{message}");
    }
    fs::remove_dir_all(dir).unwrap();
}
