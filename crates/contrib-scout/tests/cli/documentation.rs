use super::*;

const SKILL: &str = include_str!("../../../../skills/contrib-scout/SKILL.md");

#[cfg(unix)]
#[test]
fn bash_snapshot_examples_keep_the_previous_file_on_failure() {
    if Command::new("jq").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "jq is required in CI"
        );
        return;
    }
    for (document, filename, repo) in [
        (
            include_str!("../../../../README.md"),
            "agent-7-handoff.json",
            "owner/repo",
        ),
        (SKILL, "agent-7.json", "o/r"),
    ] {
        let script = document
            .split("\n```sh\n")
            .skip(1)
            .map(|block| block.split_once("\n```").unwrap().0)
            .find(|script| script.contains("contrib-scout marks ") && script.contains(filename))
            .unwrap();
        let dir = temp_dir("doc-snapshot");
        let db = dir.join("state.db");
        let save = |prefix: &str| {
            Command::new("bash")
                .args(["-c", &format!("{prefix}\n{}", script.replace("~/", "./"))])
                .current_dir(&dir)
                .env("CONTRIB_SCOUT_DB", &db)
                .env("SCOUT_BIN", env!("CARGO_BIN_EXE_contrib-scout"))
                .output()
                .unwrap()
        };
        let cli = "contrib-scout() { \"$SCOUT_BIN\" \"$@\"; }";
        let first = format!("{repo}#12");
        let second = format!("{repo}#14");
        let mark = ["--agent", "a", "mark", &first, &second, "--status", "wip"];
        assert_eq!(run(&db, &mark).0, Some(0));
        let output = save(cli);
        assert!(output.status.success(), "{output:?}");
        let path = dir.join(filename);
        let saved = std::fs::read(&path).unwrap();
        let marks = run(&db, &["marks", &first, &second]).1["marks"].clone();
        let expected = if repo == "o/r" { &marks[0] } else { &marks };
        assert_eq!(&serde_json::from_slice::<Value>(&saved).unwrap(), expected);

        // An upstream error can arrive after the command produced JSON.
        let failure = save("contrib-scout() { \"$SCOUT_BIN\" \"$@\"; return 1; }");
        assert!(!failure.status.success());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(run(&db, &["unmark", &first]).0, Some(0));
        assert!(!save(cli).status.success());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
    }
}

#[test]
fn skill_annotate_pipe_keeps_unicode_in_powershell() {
    let pipe = SKILL
        .lines()
        .find(|line| line.starts_with("gh issue list "))
        .unwrap();
    let (before_pipe, _) = SKILL.split_once(pipe).unwrap();
    let setup = before_pipe
        .split('`')
        .find(|code| code.starts_with("[Console]::OutputEncoding"))
        .unwrap();
    let script = format!(
        r#"[Console]::OutputEncoding = $OutputEncoding = [Text.Encoding]::ASCII
{setup}
function gh {{ '[{{"number":12,"title":"修复"}}]' }}
{pipe}"#
    );
    let shells: &[&str] = if cfg!(windows) {
        &["powershell", "pwsh"]
    } else {
        &["pwsh"]
    };
    for shell in shells {
        if let Some(output) = powershell(shell, &temp_dir("annotate-encoding"), &script) {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(printed(&output)[0][0]["title"], "修复", "{shell}");
        } else {
            assert!(
                std::env::var_os("GITHUB_ACTIONS").is_none(),
                "{shell} is required in CI"
            );
        }
    }
}
