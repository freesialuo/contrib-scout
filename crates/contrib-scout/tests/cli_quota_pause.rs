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
