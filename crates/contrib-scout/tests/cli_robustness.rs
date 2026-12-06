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

/// A note is one line of visible text: a control character (newline, tab,
/// carriage return), a line or paragraph separator, a bidirectional
/// embedding, override or isolate, or a note with nothing visible (combining
/// marks alone included) is a usage error on every write path (a single issue mark, each
/// `--from` line, `policy set`, `policy confirm --note`), before anything is
/// written or requested.
#[test]
fn notes_must_be_one_line_of_visible_text_on_every_write_path() {
    let fixture = Fixture::new("note-one-line");
    let bad = [
        ("two\nlines", "a line break (U+000A)"),
        ("a\ttab", "a tab (U+0009)"),
        ("cr\rhere", "a carriage return (U+000D)"),
        ("line\u{2028}separator", "a line separator (U+2028)"),
        ("para\u{2029}separator", "a paragraph separator (U+2029)"),
        ("\u{200B}\u{200D}\u{FEFF}", "no visible character"),
        (" \u{2060} \u{00AD} ", "no visible character"),
        (
            "\u{202E}gnp.exe",
            "a bidirectional control character (U+202E)",
        ),
        (
            "left\u{202A}embedded",
            "a bidirectional control character (U+202A)",
        ),
        (
            "\u{2066}isolated",
            "a bidirectional control character (U+2066)",
        ),
        (
            "isolated\u{2069}",
            "a bidirectional control character (U+2069)",
        ),
        ("\u{0301}", "no visible character"),
        (" \u{20DD}\u{FE20} ", "no visible character"),
        ("\u{FFF9}\u{FFFA}\u{FFFB}", "no visible character"),
    ];
    let path = fixture.root.join("marks.ndjson");
    for (note, expected) in bad {
        let single = fixture.run(&[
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
        ]);
        let envelope = usage_envelope(&single);
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{note:?}: {envelope}");

        fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::json!({"ref": "o/r#2", "verdict": "shortlist", "note": note})
            ),
        )
        .unwrap();
        let batch = fixture.run(&[
            "--json",
            "--agent",
            "a",
            "issue",
            "mark",
            "--from",
            &path.to_string_lossy(),
        ]);
        let envelope = usage_envelope(&batch);
        let lines = envelope["error"]["details"]["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1, "{note:?}: {envelope}");
        assert!(
            lines[0]["error"].as_str().unwrap().contains(expected),
            "{note:?}: {envelope}"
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
            note,
        ]);
        let confirm = fixture.run(&[
            "--json", "--agent", "a", "policy", "confirm", "o/r", "--note", note,
        ]);
        for output in [policy_set, confirm] {
            let envelope = usage_envelope(&output);
            let message = envelope["error"]["message"].as_str().unwrap();
            assert!(message.contains(expected), "{note:?}: {envelope}");
            assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
        }
    }
    // Nothing was written.
    let output = fixture.run(&["--json", "issue", "marks"]);
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(envelope["data"], serde_json::json!([]), "{envelope}");
    let output = fixture.run(&["--json", "policy", "list"]);
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(envelope["data"], serde_json::json!([]), "{envelope}");

    // Surrounding whitespace (a trailing newline included) is trimmed as
    // before, and visible text around invisible characters is fine.
    for note in [
        "Ends with a newline.\n",
        "\tIndented.",
        "Zero\u{200B}width inside.",
        "Cafe\u{0301} with a combining accent.",
    ] {
        let output = fixture.run(&[
            "--json",
            "--agent",
            "a",
            "issue",
            "mark",
            "o/r#3",
            "--verdict",
            "shortlist",
            "--note",
            note,
        ]);
        assert!(output.status.success(), "{note:?}: {output:?}");
    }
    // `policy set` trims its note the same way and stores it trimmed.
    let output = fixture.run(&[
        "--json",
        "--agent",
        "a",
        "policy",
        "set",
        "o/r",
        "--stance",
        "bans",
        "--evidence",
        "https://example.org/ai",
        "--note",
        "No AI contributions.\n",
    ]);
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");
    assert_eq!(
        envelope["data"]["mark"]["note"], "No AI contributions.",
        "{envelope}"
    );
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

/// A command that fails after a request reports that request and the quota
/// its response carried, from the real binary: in the JSON error envelope,
/// and on stderr under `-v`. The `gh` it runs is a script answering 404.
#[cfg(unix)]
#[test]
fn a_failure_after_a_request_reports_it_from_the_binary() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("error-meta-binary");
    let gh = fixture.root.join("gh");
    fs::write(
        &gh,
        "#!/bin/sh\nprintf 'HTTP/2.0 404 Not Found\\r\\nX-Ratelimit-Limit: 5000\\r\\nX-Ratelimit-Remaining: 4321\\r\\nX-Ratelimit-Reset: 1900000000\\r\\nX-Ratelimit-Resource: core\\r\\nContent-Type: application/json\\r\\n\\r\\n{\"message\":\"Not Found\"}'\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        fixture.root.join("config.toml"),
        format!("gh_path = '{}'\n", gh.display()),
    )
    .unwrap();

    let output = fixture.run(&["--json", "issue", "show", "o/r#99999999"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(envelope["data"], Value::Null, "{envelope}");
    assert_eq!(envelope["error"]["code"], "not_found", "{envelope}");
    assert_eq!(envelope["meta"]["requests"], 1, "{envelope}");
    assert_eq!(envelope["meta"]["served_304"], 0, "{envelope}");
    assert_eq!(
        envelope["meta"]["quota"][0]["remaining"], 4321,
        "{envelope}"
    );

    // Human mode: the request count closes stderr under `-v` only.
    let output = fixture.run(&["-v", "issue", "show", "o/r#99999998"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("error: "), "{stderr}");
    assert!(
        stderr.trim_end().ends_with("Requests: 1 (0 unchanged)"),
        "{stderr}"
    );
    let output = fixture.run(&["issue", "show", "o/r#99999997"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Requests:"), "{stderr}");
}
