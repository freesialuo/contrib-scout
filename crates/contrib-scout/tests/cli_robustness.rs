use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
            .current_dir(&self.root)
            .env("CONTRIB_SCOUT_CONFIG", self.root.join("config.toml"))
            .env("CONTRIB_SCOUT_DB", self.root.join("scout.db"))
            .env_remove("CONTRIB_SCOUT_AGENT")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn usage_envelope(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(output).trim()).unwrap();
    assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
    assert_eq!(envelope["data"], Value::Null, "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage", "{envelope}");
    assert_eq!(envelope["error"]["exit_code"], 2, "{envelope}");
    envelope
}

#[test]
fn clap_errors_emit_the_error_envelope_in_json_modes() {
    let fixture = Fixture::new("clap-json");
    for args in [
        &["--json", "issue", "show", "owner/repo"][..],
        &["--ndjson", "issue", "show", "owner/repo"],
        &["issue", "show", "owner/repo", "--json"],
        &["--json", "frobnicate"],
        &["--json", "issue"],
        &["--ndjson", "issue"],
    ] {
        let output = fixture.run(args);
        usage_envelope(&output);
        assert!(!output.stderr.is_empty(), "{args:?}: {output:?}");
    }

    for args in [&["issue", "show", "owner/repo"][..], &["issue"]] {
        let output = fixture.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(!output.stderr.is_empty(), "{args:?}: {output:?}");
    }

    // With no env-backed arguments set, clap reports a bare `issue` as
    // DisplayHelpOnMissingArgumentOrSubcommand and renders the whole help
    // page; the envelope carries a short message instead. Parsing fails
    // before any file is touched, so the default paths are never used.
    for flag in ["--json", "--ndjson"] {
        let output = Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
            .current_dir(&fixture.root)
            .env_remove("CONTRIB_SCOUT_DB")
            .env_remove("CONTRIB_SCOUT_CONFIG")
            .env_remove("CONTRIB_SCOUT_AGENT")
            .args([flag, "issue"])
            .output()
            .unwrap();
        let envelope = usage_envelope(&output);
        assert_eq!(
            envelope["error"]["message"],
            "a subcommand or argument is missing; see --help"
        );
        assert!(!output.stderr.is_empty(), "{output:?}");
    }
}

#[test]
fn help_and_version_still_exit_zero() {
    let fixture = Fixture::new("clap-help");
    for args in [
        &["--help"][..],
        &["--version"],
        &["--json", "--help"],
        &["--json", "--version"],
        &["issue", "--help"],
    ] {
        let output = fixture.run(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(!output.stdout.is_empty(), "{args:?}: {output:?}");
    }
}

#[test]
fn policy_evidence_with_multibyte_path_does_not_panic() {
    let fixture = Fixture::new("policy-multibyte");
    let run = |evidence: &str| {
        fixture.run(&[
            "--json",
            "--offline",
            "--agent",
            "a",
            "policy",
            "set",
            "ab/repo",
            "--stance",
            "allows",
            "--evidence",
            evidence,
            "--note",
            "x",
        ])
    };
    let multibyte = run("贡献指南.md");
    assert_ne!(multibyte.status.code(), Some(101), "{multibyte:?}");
    let plain = run("guide.md");
    assert_eq!(
        multibyte.status.code(),
        plain.status.code(),
        "{multibyte:?}"
    );
    let envelope: Value = serde_json::from_str(stdout(&multibyte).trim()).unwrap();
    assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
}

#[test]
fn issue_mark_until_overflow_is_a_usage_error() {
    let fixture = Fixture::new("until-overflow");
    for until in ["100000000d", "99999999999999999d"] {
        let output = fixture.run(&[
            "--json",
            "--agent",
            "a",
            "issue",
            "mark",
            "o/r#1",
            "--verdict",
            "shortlist",
            "--note",
            "n",
            "--until",
            until,
        ]);
        assert_ne!(output.status.code(), Some(101), "{until}: {output:?}");
        usage_envelope(&output);
    }
}

#[test]
fn candidates_min_score_must_be_finite_and_in_range() {
    let fixture = Fixture::new("min-score");
    for value in ["NaN", "inf", "-inf", "-1", "100.5", "abc"] {
        let output = fixture.run(&["candidates", "--min-score", value]);
        assert_eq!(output.status.code(), Some(2), "{value}: {output:?}");
    }
    for value in ["0", "55.5", "100"] {
        let output = fixture.run(&["--json", "candidates", "--min-score", value]);
        assert!(output.status.success(), "{value}: {output:?}");
    }
}

/// Issue numbers above `i64::MAX` (the store's integer range) are rejected
/// where the reference is parsed, as a usage error, by every command that
/// takes one; `i64::MAX` itself is still accepted.
#[test]
fn issue_numbers_beyond_the_store_range_are_usage_errors() {
    let fixture = Fixture::new("number-range");
    for number in ["9223372036854775808", "18446744073709551615"] {
        let reference = format!("o/r#{number}");
        let url = format!("https://github.com/o/r/issues/{number}");
        let mark = [
            "issue",
            "mark",
            &reference,
            "--verdict",
            "shortlist",
            "--note",
            "n",
        ];
        let commands: [&[&str]; 9] = [
            &mark,
            &[
                "issue",
                "mark",
                &url,
                "--verdict",
                "shortlist",
                "--note",
                "n",
            ],
            &["issue", "unmark", &reference],
            &["--offline", "issue", "show", &reference],
            &["gate", "start", &reference],
            &["gate", "pr", &reference],
            &["gate", "log", &reference],
            &["claim", "renew", &reference],
            &[
                "claim",
                "submit",
                &reference,
                "--pr",
                "https://github.com/o/r/pull/1",
            ],
        ];
        for args in commands {
            let mut full = vec!["--json", "--agent", "a"];
            full.extend_from_slice(args);
            let envelope = usage_envelope(&fixture.run(&full));
            assert!(
                envelope["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("9223372036854775807"),
                "{args:?}: {envelope}"
            );
        }
    }
    let output = fixture.run(&[
        "--json",
        "--agent",
        "a",
        "issue",
        "mark",
        "o/r#9223372036854775807",
        "--verdict",
        "shortlist",
        "--note",
        "n",
    ]);
    assert!(output.status.success(), "{output:?}");
}

/// Notes are capped at 2000 characters (not bytes) when written: a single
/// issue mark, each `--from` line, `policy set` and `policy confirm --note`.
/// A longer note already in the database still reads back.
#[test]
fn notes_over_2000_characters_are_refused_on_write_only() {
    use contrib_scout_core::issue_marks::{IssueMark, IssueVerdict};
    let fixture = Fixture::new("note-cap");
    let at_limit = "é".repeat(2000);
    let over = "é".repeat(2001);
    let mark = |note: &str| {
        fixture.run(&[
            "--json",
            "--agent",
            "a",
            "issue",
            "mark",
            "o/r#1",
            "--verdict",
            "shortlist",
            "--note",
            note,
        ])
    };
    let envelope = usage_envelope(&mark(&over));
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("2001") && message.contains("2000"),
        "{message}"
    );
    let output = mark(&format!("  {at_limit}  "));
    assert!(output.status.success(), "{output:?}");

    let path = fixture.root.join("marks.ndjson");
    let line = |n: u32, note: &str| {
        serde_json::json!({"ref": format!("o/r#{n}"), "verdict": "shortlist", "note": note})
            .to_string()
    };
    fs::write(
        &path,
        format!("{}\n{}\n", line(2, "Short."), line(3, &over)),
    )
    .unwrap();
    let path = path.to_string_lossy().into_owned();
    let envelope =
        usage_envelope(&fixture.run(&["--json", "--agent", "a", "issue", "mark", "--from", &path]));
    let lines = envelope["error"]["details"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{envelope}");
    assert_eq!(lines[0]["line"], 2, "{envelope}");
    assert!(
        lines[0]["error"].as_str().unwrap().contains("2000"),
        "{envelope}"
    );

    let policy_set = fixture.run(&[
        "--json",
        "--agent",
        "a",
        "policy",
        "set",
        "o/r",
        "--stance",
        "bans",
        "--evidence",
        "AI_POLICY.md",
        "--note",
        &over,
    ]);
    let confirm = fixture.run(&[
        "--json", "--agent", "a", "policy", "confirm", "o/r", "--note", &over,
    ]);
    for output in [policy_set, confirm] {
        let envelope = usage_envelope(&output);
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains("2000"), "{envelope}");
    }

    // A note stored before the cap existed keeps working everywhere it is read.
    let long = "x".repeat(5000);
    let mut store = contrib_scout_core::store::Store::open(fixture.root.join("scout.db")).unwrap();
    store
        .put_issue_mark(&IssueMark {
            issue: "o/r#4".parse().unwrap(),
            verdict: IssueVerdict::Shortlist,
            reason: None,
            note: long.clone(),
            seen_updated_at: None,
            seen_comments: None,
            marked_by: "old-agent".parse().unwrap(),
            marked_at: chrono::Utc::now(),
            expires_at: None,
        })
        .unwrap();
    drop(store);
    let output = fixture.run(&["--json", "issue", "marks"]);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout(&output).contains(&long));
    // `status` lists only shortlist marks that `candidates` would list; this
    // issue is not indexed, so the mark is read (no error) and counted as hidden
    // along with the shortlist marks written above.
    let output = fixture.run(&["--json", "status"]);
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(
        envelope["data"]["shortlisted_hidden"]["not_indexed"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "{envelope}"
    );
}
