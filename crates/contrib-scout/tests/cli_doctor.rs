//! `doctor` and the sync-health fields of `track list`, on seeded databases.
//! No test here reaches the network: `doctor` without `--live` sends no
//! requests, and `gh_path` points at a missing file or at this binary.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::models::{IssueRef, IssueRow, IssueState};
use contrib_scout_core::store::{Store, SyncState};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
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
        self.run_with_db(&self.db_path(), args)
    }

    fn run_with_db(&self, db: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_contrib-scout"))
            .current_dir(&self.root)
            .env("CONTRIB_SCOUT_CONFIG", self.config_path())
            .env("CONTRIB_SCOUT_DB", db)
            .env_remove("CONTRIB_SCOUT_AGENT")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("scout.db")
    }

    fn write_config(&self, text: &str) {
        fs::write(self.config_path(), text).unwrap();
    }

    /// `gh_path` as a TOML literal string (no escaping of Windows backslashes).
    fn use_gh(&self, gh: &Path) {
        self.write_config(&format!("gh_path = '{}'\n", gh.display()));
    }

    fn missing_gh(&self) -> PathBuf {
        self.root.join("no-such-gh.exe")
    }
}

/// A stand-in `gh`: this binary also answers `--version` and exits 0.
fn fake_gh() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_contrib-scout"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn envelope(output: &Output) -> Value {
    let envelope: Value = serde_json::from_str(stdout(output).trim())
        .unwrap_or_else(|e| panic!("bad JSON ({e}): {output:?}"));
    assert_eq!(envelope["schema"], "contrib-scout/v1", "{envelope}");
    envelope
}

fn problems(envelope: &Value) -> Vec<String> {
    envelope["data"]["problems"]
        .as_array()
        .unwrap_or_else(|| panic!("problems missing: {envelope}"))
        .iter()
        .map(|p| p.as_str().unwrap().to_owned())
        .collect()
}

fn row(repo: &str, number: u64, state: IssueState) -> (IssueRow, Value) {
    let now = Utc::now();
    (
        IssueRow {
            issue: IssueRef::new(repo.parse().unwrap(), number),
            title: format!("Issue {number}"),
            state,
            labels: Vec::new(),
            assignees: Vec::new(),
            comments: 0,
            created_at: Some(now),
            updated_at: now,
            fetched_at: now,
        },
        json!({ "number": number }),
    )
}

/// Tracks `a/synced` (complete pass 5 minutes ago, 2 open issues and 1 closed)
/// and `a/never` (no sync state).
fn seed_tracked(fixture: &Fixture) {
    let mut store = Store::open(fixture.db_path()).unwrap();
    let now = Utc::now();
    for repo in ["a/synced", "a/never"] {
        store
            .add_tracked(&repo.parse().unwrap(), Some(&"a1".parse().unwrap()), now)
            .unwrap();
    }
    let at = now - TimeDelta::minutes(5);
    store
        .save_sync_state(
            &"a/synced".parse().unwrap(),
            &SyncState {
                since: Some(at),
                last_full_at: Some(at),
                last_sync_at: Some(at),
                partial: false,
                pass_started_at: None,
                full_cursor: None,
            },
        )
        .unwrap();
    store
        .save_issues(&[
            row("a/synced", 1, IssueState::Open),
            row("a/synced", 2, IssueState::Open),
            row("a/synced", 3, IssueState::Closed),
        ])
        .unwrap();
}

#[test]
fn doctor_reports_missing_gh_and_missing_db_without_requests() {
    let fixture = Fixture::new("doctor-no-gh");
    fixture.use_gh(&fixture.missing_gh());

    let output = fixture.run(&["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope = envelope(&output);
    assert!(
        envelope.get("error").is_none_or(Value::is_null),
        "{envelope}"
    );
    assert_eq!(envelope["meta"]["requests"], 0);
    let data = &envelope["data"];
    assert_eq!(data["gh"]["found"], false, "{data}");
    assert_eq!(data["gh"]["required"], true, "{data}");
    assert!(data["gh"].get("version").is_none_or(Value::is_null));
    assert_eq!(data["auth"]["checked"], false, "{data}");
    assert_eq!(data["db"]["exists"], false, "{data}");
    assert_eq!(
        data["db"]["path"].as_str().map(PathBuf::from),
        Some(fixture.db_path())
    );
    assert_eq!(data["config"]["exists"], true);
    assert_eq!(data["config"]["valid"], true);
    assert_eq!(
        data["tracked"],
        json!({"total": 0, "stale": 0, "never_synced": 0})
    );
    assert_eq!(data["quota"], Value::Null);
    let problems = problems(&envelope);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("gh"), "{problems:?}");
    assert!(
        !fixture.db_path().exists(),
        "doctor must not create the database"
    );

    let human = fixture.run(&["doctor"]);
    assert_eq!(human.status.code(), Some(1), "{human:?}");
    let text = stdout(&human);
    assert!(text.contains("[FAIL] gh"), "{text}");
    assert!(text.contains("not created yet"), "{text}");
    assert!(text.contains("1 problem"), "{text}");
}

#[test]
fn doctor_passes_with_a_working_gh_and_reports_tracked_counts() {
    let fixture = Fixture::new("doctor-ok");
    fixture.use_gh(&fake_gh());
    seed_tracked(&fixture);

    let output = fixture.run(&["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope = envelope(&output);
    assert_eq!(envelope["meta"]["requests"], 0);
    let data = &envelope["data"];
    assert_eq!(problems(&envelope), Vec::<String>::new(), "{data}");
    assert_eq!(data["gh"]["found"], true, "{data}");
    assert!(
        data["gh"]["version"]
            .as_str()
            .is_some_and(|v| v.starts_with("contrib-scout ")),
        "{data}"
    );
    assert!(data["gh"]["path"].is_string(), "{data}");
    assert_eq!(data["auth"]["checked"], false);
    assert!(data["auth"].get("ok").is_none_or(Value::is_null));
    assert_eq!(data["db"]["exists"], true);
    // The current schema version: one per migration the core crate ships.
    let current = contrib_scout_core::store::schema::MIGRATIONS.len();
    assert_eq!(data["db"]["schema_version"], current, "{data}");
    assert_eq!(data["db"]["writable"], true);
    assert_eq!(
        data["tracked"],
        json!({"total": 2, "stale": 1, "never_synced": 1})
    );
    let resources = data["quota"]["resources"].as_array().expect("quota shape");
    assert_eq!(resources.len(), 3, "{data}");
    assert!(data["quota"]["windows"]["per_hour"]["limit"].is_number());

    let text = stdout(&fixture.run(&["doctor"]));
    assert!(text.contains("[ok]   gh"), "{text}");
    assert!(
        text.contains("2 tracked, 1 stale, 1 never synced"),
        "{text}"
    );
    assert!(text.contains("No problems found"), "{text}");
}

#[test]
fn doctor_reports_an_invalid_config_file() {
    let fixture = Fixture::new("doctor-bad-config");
    fixture.write_config(&format!(
        "gh_path = '{}'\nmax_requests = 0\n",
        fake_gh().display()
    ));
    let output = fixture.run(&["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope = envelope(&output);
    let data = &envelope["data"];
    assert_eq!(data["config"]["exists"], true);
    assert_eq!(data["config"]["valid"], false);
    assert!(
        data["config"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("max_requests")),
        "{data}"
    );
    let problems = problems(&envelope);
    assert!(
        problems.iter().any(|p| p.contains("config")),
        "{problems:?}"
    );

    fixture.write_config("not = [valid");
    let output = fixture.run(&["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(envelope_of_doctor(&output)["config"]["valid"], false);
}

fn envelope_of_doctor(output: &Output) -> Value {
    envelope(output)["data"].clone()
}

#[test]
fn doctor_live_is_skipped_offline() {
    let fixture = Fixture::new("doctor-live-offline");
    fixture.use_gh(&fake_gh());
    let output = fixture.run(&["--json", "--offline", "doctor", "--live"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope = envelope(&output);
    assert_eq!(envelope["meta"]["requests"], 0);
    let auth = &envelope["data"]["auth"];
    assert_eq!(auth["checked"], false, "{auth}");
    assert!(
        auth["detail"]
            .as_str()
            .is_some_and(|d| d.contains("offline")),
        "{auth}"
    );
}

#[test]
fn doctor_live_reports_an_auth_failure_instead_of_crashing() {
    // The stand-in gh rejects `gh api ...` (usage error, no HTTP envelope),
    // so the live check fails locally without touching the network.
    let fixture = Fixture::new("doctor-live-fails");
    fixture.use_gh(&fake_gh());
    let output = fixture.run(&["--json", "doctor", "--live"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope = envelope(&output);
    assert!(
        envelope.get("error").is_none_or(Value::is_null),
        "{envelope}"
    );
    let auth = &envelope["data"]["auth"];
    assert_eq!(auth["checked"], true, "{auth}");
    assert_eq!(auth["ok"], false, "{auth}");
    assert!(auth["detail"].is_string(), "{auth}");
    let problems = problems(&envelope);
    assert!(
        problems.iter().any(|p| p.contains("authentication")),
        "{problems:?}"
    );
}

#[test]
fn track_list_reports_sync_health() {
    let fixture = Fixture::new("track-health");
    seed_tracked(&fixture);

    let output = fixture.run(&["--json", "track", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope = envelope(&output);
    let entries = envelope["data"].as_array().unwrap();
    assert_eq!(entries.len(), 2);

    let never = &entries[0];
    assert_eq!(never["repo"], "a/never");
    assert_eq!(never["added_by"], "a1");
    assert!(never["added_at"].is_string());
    assert_eq!(never["last_sync_at"], Value::Null);
    assert_eq!(never["partial"], Value::Null);
    assert_eq!(never["open_issues"], Value::Null);
    assert_eq!(never["stale"], true);

    let synced = &entries[1];
    assert_eq!(synced["repo"], "a/synced");
    assert!(synced["last_sync_at"].is_string(), "{synced}");
    assert_eq!(synced["partial"], false);
    assert_eq!(synced["open_issues"], 2);
    assert_eq!(synced["stale"], false);

    // A 1-minute issue-index TTL makes the 5-minute-old pass stale.
    fixture.write_config("issue_index_ttl = '1m'\n");
    let stale = self::envelope(&fixture.run(&["--json", "track", "list"]));
    assert_eq!(stale["data"][1]["stale"], true);

    // An invalid config does not break the local listing: default TTL + warning.
    fixture.write_config("not = [valid");
    let output = fixture.run(&["--json", "track", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let fallback = self::envelope(&output);
    assert_eq!(fallback["data"][1]["stale"], false, "default 1h TTL");
    assert!(
        fallback["meta"]["warnings"][0]
            .as_str()
            .is_some_and(|w| w.contains("issue_index_ttl")),
        "{fallback}"
    );
    fixture.write_config("");

    let text = stdout(&fixture.run(&["track", "list"]));
    assert!(text.contains("a/never  (added "), "{text}");
    assert!(text.contains("never synced"), "{text}");
    assert!(text.contains("2 open issues"), "{text}");
}

/// Names of the entries directly under `dir`, sorted.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn doctor_probes_that_a_missing_database_can_be_created_and_leaves_nothing() {
    let fixture = Fixture::new("doctor-db-probe");
    fixture.use_gh(&fake_gh());
    // The parent chain does not exist yet: the probe runs in the nearest
    // existing ancestor (the fixture root) and creates no directories.
    let db = fixture.root.join("missing").join("deeper").join("scout.db");
    let output = fixture.run_with_db(&db, &["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let data = &envelope(&output)["data"];
    assert_eq!(data["db"]["exists"], false, "{data}");
    assert_eq!(data["db"]["writable"], true, "{data}");
    assert_eq!(entries(&fixture.root), ["config.toml"], "probe cleaned up");

    let output = fixture.run(&["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(envelope(&output)["data"]["db"]["writable"], true);
    assert_eq!(entries(&fixture.root), ["config.toml"], "probe cleaned up");
}

#[test]
fn doctor_reports_a_database_path_under_a_regular_file() {
    let fixture = Fixture::new("doctor-db-under-file");
    fixture.use_gh(&fake_gh());
    let blocker = fixture.root.join("blocker");
    fs::write(&blocker, "not a directory").unwrap();
    let db = blocker.join("sub").join("scout.db");
    let output = fixture.run_with_db(&db, &["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope = envelope(&output);
    let data = &envelope["data"];
    assert_eq!(data["db"]["exists"], false, "{data}");
    assert_eq!(data["db"]["writable"], false, "{data}");
    let problems = problems(&envelope);
    assert!(
        problems.iter().any(|p| p.contains("not a directory")),
        "{problems:?}"
    );
    assert!(blocker.is_file());
    assert_eq!(entries(&fixture.root), ["blocker", "config.toml"]);
}

#[cfg(unix)]
#[test]
fn doctor_reports_a_database_under_a_read_only_directory() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("doctor-db-read-only");
    fixture.use_gh(&fake_gh());
    let locked = fixture.root.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    // Root ignores directory permissions; nothing to test then.
    let writable_anyway = fs::write(locked.join("x"), "").is_ok();
    if !writable_anyway {
        let output = fixture.run_with_db(&locked.join("scout.db"), &["--json", "doctor"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let envelope = envelope(&output);
        assert_eq!(envelope["data"]["db"]["writable"], false, "{envelope}");
        assert!(
            problems(&envelope)
                .iter()
                .any(|p| p.contains("cannot create the database")),
            "{envelope}"
        );
        assert!(entries(&locked).is_empty());
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn doctor_live_keeps_its_report_when_the_quota_table_is_damaged() {
    let fixture = Fixture::new("doctor-no-quota-table");
    fixture.use_gh(&fake_gh());
    drop(Store::open(fixture.db_path()).unwrap());
    rusqlite::Connection::open(fixture.db_path())
        .unwrap()
        .execute_batch("DROP TABLE quota;")
        .unwrap();

    for args in [&["--json", "doctor", "--live"][..], &["--json", "doctor"]] {
        let output = fixture.run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let envelope = envelope(&output);
        assert!(
            envelope.get("error").is_none_or(Value::is_null),
            "{args:?}: {envelope}"
        );
        let problems = problems(&envelope);
        assert!(
            problems.iter().any(|p| p.contains("quota")),
            "{args:?}: {problems:?}"
        );
    }
}

#[cfg(windows)]
#[test]
fn doctor_reports_a_database_under_a_write_denied_directory() {
    /// Removes the deny entry even if an assertion fails, so the fixture
    /// directory stays deletable.
    struct Deny<'a>(&'a Path);
    impl Drop for Deny<'_> {
        fn drop(&mut self) {
            let _ = Command::new("icacls")
                .arg(self.0)
                .args(["/remove:d", "*S-1-1-0"])
                .output();
        }
    }
    let fixture = Fixture::new("doctor-db-denied");
    fixture.use_gh(&fake_gh());
    let locked = fixture.root.join("locked");
    fs::create_dir(&locked).unwrap();
    let denied = Command::new("icacls")
        .arg(&locked)
        .args(["/deny", "*S-1-1-0:(W,AD)"])
        .output();
    let Ok(denied) = denied else { return };
    if !denied.status.success() {
        return;
    }
    let guard = Deny(&locked);
    let output = fixture.run_with_db(&locked.join("scout.db"), &["--json", "doctor"]);
    drop(guard);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope = envelope(&output);
    assert_eq!(envelope["data"]["db"]["writable"], false, "{envelope}");
    assert!(
        problems(&envelope)
            .iter()
            .any(|p| p.contains("cannot create the database")),
        "{envelope}"
    );
    assert!(entries(&locked).is_empty());
}

#[cfg(windows)]
#[test]
fn doctor_probes_directory_creation_when_parent_directories_are_missing() {
    /// Files may be added, subdirectories may not (deny AD only).
    struct Deny<'a>(&'a Path);
    impl Drop for Deny<'_> {
        fn drop(&mut self) {
            let _ = Command::new("icacls")
                .arg(self.0)
                .args(["/remove:d", "*S-1-1-0"])
                .output();
        }
    }
    let fixture = Fixture::new("doctor-db-no-subdirs");
    fixture.use_gh(&fake_gh());
    let locked = fixture.root.join("locked");
    fs::create_dir(&locked).unwrap();
    let denied = Command::new("icacls")
        .arg(&locked)
        .args(["/deny", "*S-1-1-0:(AD)"])
        .output();
    let Ok(denied) = denied else { return };
    if !denied.status.success() {
        return;
    }
    let guard = Deny(&locked);
    // Directly in `locked`: only a file is needed, which is allowed.
    let direct = fixture.run_with_db(&locked.join("scout.db"), &["--json", "doctor"]);
    // Under a missing `sub`: Store::open would have to create a directory.
    let nested = fixture.run_with_db(&locked.join("sub").join("scout.db"), &["--json", "doctor"]);
    drop(guard);

    assert_eq!(direct.status.code(), Some(0), "{direct:?}");
    assert_eq!(envelope(&direct)["data"]["db"]["writable"], true);
    assert_eq!(nested.status.code(), Some(1), "{nested:?}");
    let envelope = envelope(&nested);
    assert_eq!(envelope["data"]["db"]["writable"], false, "{envelope}");
    assert!(
        problems(&envelope)
            .iter()
            .any(|p| p.contains("cannot create the database")),
        "{envelope}"
    );
    assert!(entries(&locked).is_empty(), "{:?}", entries(&locked));
}

#[test]
fn doctor_existing_database_open_elsewhere_is_writable() {
    let fixture = Fixture::new("doctor-db-shared");
    fixture.use_gh(&fake_gh());
    drop(Store::open(fixture.db_path()).unwrap());
    // Another process-like holder of the database with SQLite's normal sharing.
    let other = rusqlite::Connection::open(fixture.db_path()).unwrap();
    other
        .query_row("SELECT COUNT(*) FROM tracked_repos", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    let output = fixture.run(&["--json", "doctor"]);
    drop(other);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope = envelope(&output);
    assert_eq!(envelope["data"]["db"]["writable"], true, "{envelope}");
    assert!(envelope["data"]["db"].get("detail").is_none(), "{envelope}");
}

#[test]
fn doctor_existing_database_writable_is_the_effective_access() {
    let fixture = Fixture::new("doctor-db-read-only-file");
    fixture.use_gh(&fake_gh());
    drop(Store::open(fixture.db_path()).unwrap());
    let db = fixture.db_path();
    let mut permissions = fs::metadata(&db).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&db, permissions.clone()).unwrap();
    // What this user can actually do (root on Unix writes a 0444 file anyway).
    let can_write = fs::OpenOptions::new().write(true).open(&db).is_ok();

    let output = fixture.run(&["--json", "doctor"]);
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&db, permissions).unwrap();

    let envelope = envelope(&output);
    assert_eq!(envelope["data"]["db"]["writable"], can_write, "{envelope}");
    if !can_write {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            problems(&envelope).iter().any(|p| p.contains("writable")),
            "{envelope}"
        );
    }
}
