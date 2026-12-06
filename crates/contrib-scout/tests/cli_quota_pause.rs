//! `quota` reports the server-requested pause shared by all agents.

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

fn resource<'a>(data: &'a Value, name: &str) -> &'a Value {
    data["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["resource"] == name)
        .unwrap()
}

#[test]
fn quota_shows_an_active_shared_pause() {
    use contrib_scout_core::coordinator::Resource;
    let fixture = Fixture::new("quota-pause");

    // No pause yet: the fields exist and are null; no pause line.
    let output = fixture.run(&["--json", "quota"]);
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    for name in ["core", "search", "graphql"] {
        let entry = resource(&envelope["data"], name);
        assert_eq!(entry["blocked_until"], Value::Null, "{entry}");
        assert_eq!(entry["blocked_status"], Value::Null, "{entry}");
        assert!(entry["requests_last_hour"].is_number(), "{entry}");
    }
    assert!(!stdout(&fixture.run(&["quota"])).contains("Paused by GitHub"));

    let now = chrono::Utc::now();
    let until = now + chrono::TimeDelta::seconds(120);
    contrib_scout_core::store::Store::open(fixture.root.join("scout.db"))
        .unwrap()
        .record_pause(Resource::Search, until, 429, now)
        .unwrap();

    let output = fixture.run(&["--json", "quota"]);
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let search = resource(&envelope["data"], "search");
    let blocked: chrono::DateTime<chrono::Utc> = search["blocked_until"]
        .as_str()
        .expect("blocked_until is a timestamp")
        .parse()
        .unwrap();
    assert!(
        blocked >= until && blocked <= until + chrono::TimeDelta::seconds(1),
        "{search}"
    );
    assert_eq!(search["blocked_status"], 429, "{search}");
    assert_eq!(
        resource(&envelope["data"], "core")["blocked_until"],
        Value::Null
    );
    assert_eq!(envelope["meta"]["requests"], 0);

    let human = stdout(&fixture.run(&["quota"]));
    assert!(human.contains("RESOURCE"), "{human}");
    assert!(human.contains("Paused by GitHub: search until"), "{human}");
    assert!(human.contains("HTTP 429"), "{human}");
}

#[test]
fn a_shared_pause_puts_its_deadline_in_the_error_envelope() {
    use contrib_scout_core::coordinator::Resource;
    let fixture = Fixture::new("pause-envelope");
    let now = chrono::Utc::now();
    let until = now + chrono::TimeDelta::seconds(600);
    contrib_scout_core::store::Store::open(fixture.root.join("scout.db"))
        .unwrap()
        .record_pause(Resource::Core, until, 429, now)
        .unwrap();

    // 600s > max_retry_wait: the gateway fails at once without sending.
    let output = fixture.run(&["--json", "issue", "show", "o/r#1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let error = &envelope["error"];
    assert_eq!(error["code"], "http_status", "{error}");
    assert_eq!(error["exit_code"], 1, "{error}");
    assert_eq!(error["details"]["status"], 429, "{error}");
    let retry_at: chrono::DateTime<chrono::Utc> = error["details"]["retry_at"]
        .as_str()
        .expect("details.retry_at is the shared deadline")
        .parse()
        .unwrap();
    assert!(
        retry_at >= until && retry_at <= until + chrono::TimeDelta::seconds(1),
        "{error}"
    );
    let wait = error["retry_after_secs"]
        .as_u64()
        .expect("retry_after_secs");
    assert!((590..=601).contains(&wait), "{error}");
    let hint = error["hint"].as_str().unwrap();
    assert!(hint.contains("retry_after_secs"), "{error}");
    // Outside a gate the cache is a valid way to continue.
    assert!(hint.contains("--offline"), "{error}");
    assert_eq!(envelope["meta"]["requests"], 0, "{envelope}");

    // A gate fails closed with the same error, but its hint never offers
    // --offline (gates refuse it), on stdout and stderr alike.
    let output = fixture.run(&["--json", "--agent", "a1", "gate", "start", "o/r#1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let error = &envelope["error"];
    assert_eq!(error["code"], "http_status", "{error}");
    assert!(error["retry_after_secs"].is_u64(), "{error}");
    let hint = error["hint"].as_str().unwrap();
    assert!(hint.contains("retry_after_secs"), "{error}");
    assert!(!hint.contains("--offline"), "{error}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("hint: {hint}")), "{stderr}");
}
