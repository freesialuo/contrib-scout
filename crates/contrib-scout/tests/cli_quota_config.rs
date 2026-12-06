//! `quota` per-agent usage and headroom; `config list`. Both are local only.

use serde_json::{json, Value};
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

    fn write_config(&self, contents: &str) {
        fs::write(self.root.join("config.toml"), contents).unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn envelope(output: &Output) -> Value {
    serde_json::from_str(stdout(output).trim()).unwrap()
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
fn quota_reports_usage_per_agent_and_usable_headroom() {
    use contrib_scout_core::coordinator::{QuotaSnapshot, Resource};
    use contrib_scout_core::models::AgentId;
    let fixture = Fixture::new("quota-agents");

    // Empty log: no agents, usable unknown without a snapshot.
    let output = fixture.run(&["--json", "quota"]);
    assert!(output.status.success(), "{output:?}");
    let empty = envelope(&output);
    assert_eq!(empty["data"]["agents"], json!([]));
    assert_eq!(resource(&empty["data"], "core")["usable"], Value::Null);
    assert!(stdout(&fixture.run(&["quota"])).contains("No requests in the last hour"));

    let now = chrono::Utc::now();
    let mut store = contrib_scout_core::store::Store::open(fixture.root.join("scout.db")).unwrap();
    let a1: AgentId = "agent-a1".parse().unwrap();
    let b2: AgentId = "agent-b2".parse().unwrap();
    for resource in [Resource::Core, Resource::Search] {
        store
            .log_request(resource, Some(&a1), Some(200), now)
            .unwrap();
    }
    store
        .log_request(
            Resource::Core,
            Some(&a1),
            Some(200),
            now - chrono::TimeDelta::minutes(5),
        )
        .unwrap();
    store
        .log_request(
            Resource::Core,
            None,
            Some(200),
            now - chrono::TimeDelta::minutes(10),
        )
        .unwrap();
    store
        .log_request(
            Resource::Core,
            Some(&b2),
            Some(200),
            now - chrono::TimeDelta::hours(2),
        )
        .unwrap();
    let reset_at = now + chrono::TimeDelta::minutes(30);
    for (resource, remaining) in [(Resource::Core, 620), (Resource::Search, 3)] {
        store
            .record_quota(&QuotaSnapshot {
                resource,
                limit: 5000,
                remaining,
                reset_at,
                observed_at: now,
            })
            .unwrap();
    }
    // A graphql snapshot whose reset has passed no longer limits anything.
    store
        .record_quota(&QuotaSnapshot {
            resource: Resource::Graphql,
            limit: 5000,
            remaining: 0,
            reset_at: now - chrono::TimeDelta::minutes(1),
            observed_at: now - chrono::TimeDelta::hours(1),
        })
        .unwrap();
    // One core request still in flight since the snapshot.
    store
        .log_request(Resource::Core, Some(&a1), None, now)
        .unwrap();
    drop(store);

    let output = fixture.run(&["--json", "quota"]);
    assert!(output.status.success(), "{output:?}");
    let envelope = envelope(&output);
    assert_eq!(envelope["schema"], "contrib-scout/v1");
    assert_eq!(envelope["meta"]["requests"], 0, "zero network requests");
    assert_eq!(
        envelope["data"]["agents"],
        json!([
            {"agent": "agent-a1", "last_minute": 3, "last_hour": 4},
            {"agent": null, "last_minute": 0, "last_hour": 1},
        ])
    );
    // usable mirrors the reservation check: core 620 - 1 in flight - 500,
    // search 3 - 5 floored at 0, graphql null (its reset has passed).
    assert_eq!(resource(&envelope["data"], "core")["usable"], 119);
    assert_eq!(resource(&envelope["data"], "search")["usable"], 0);
    assert_eq!(
        resource(&envelope["data"], "graphql")["usable"],
        Value::Null
    );
    assert!(resource(&envelope["data"], "graphql")["snapshot"].is_object());
    // Existing fields are unchanged.
    assert_eq!(resource(&envelope["data"], "core")["requests_last_hour"], 4);
    assert_eq!(envelope["data"]["windows"]["per_hour"]["used"], 5);

    let human = stdout(&fixture.run(&["quota"]));
    assert!(human.contains("USABLE"), "{human}");
    assert!(human.contains("AGENT"), "{human}");
    let a1_line = human
        .lines()
        .find(|line| line.starts_with("agent-a1"))
        .unwrap_or_else(|| panic!("{human}"));
    assert_eq!(
        a1_line.split_whitespace().collect::<Vec<_>>(),
        ["agent-a1", "3", "4"]
    );
    let graphql_line = human
        .lines()
        .find(|line| line.starts_with("graphql"))
        .unwrap_or_else(|| panic!("{human}"));
    assert_eq!(
        graphql_line.split_whitespace().nth(4),
        Some("-"),
        "USABLE column: {human}"
    );
    assert!(human.contains("(anonymous)"), "{human}");
    assert!(!human.contains("agent-b2"), "older than an hour: {human}");
}

fn entry<'a>(data: &'a Value, key: &str) -> &'a Value {
    data.as_array()
        .unwrap()
        .iter()
        .find(|e| e["key"] == key)
        .unwrap_or_else(|| panic!("{key} missing from {data}"))
}

fn data_of(fixture: &Fixture, args: &[&str]) -> Value {
    let output = fixture.run(args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    envelope(&output)["data"].clone()
}

#[test]
fn config_list_shows_every_key_with_its_default() {
    use contrib_scout_core::config::Config;
    let fixture = Fixture::new("config-list");

    // No config file: every key, all at their defaults.
    let output = fixture.run(&["--json", "config", "list"]);
    assert!(output.status.success(), "{output:?}");
    let envelope = envelope(&output);
    assert_eq!(envelope["schema"], "contrib-scout/v1");
    assert_eq!(envelope["meta"]["requests"], 0, "zero network requests");
    let data = &envelope["data"];
    let mut listed: Vec<String> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["key"].as_str().unwrap().to_owned())
        .collect();
    let mut keys = Config::keys();
    listed.sort();
    keys.sort();
    assert_eq!(listed, keys);
    assert!(data
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["is_default"] == true && e["value"] == e["default"]));
    assert_eq!(
        entry(data, "claim_lease"),
        &json!({"key": "claim_lease", "value": "48h", "default": "48h", "is_default": true})
    );
    assert!(
        !fixture.root.join("scout.db").exists(),
        "never opens the database"
    );

    // Changed values show next to their defaults, whatever their type.
    fixture.write_config("claim_lease = '24h'\nmax_requests = 7\napi_rate = 2.0\n");
    let data = data_of(&fixture, &["--json", "config", "list"]);
    assert_eq!(
        entry(&data, "claim_lease"),
        &json!({"key": "claim_lease", "value": "24h", "default": "48h", "is_default": false})
    );
    assert_eq!(
        entry(&data, "max_requests"),
        &json!({"key": "max_requests", "value": 7, "default": 50, "is_default": false})
    );
    // Set explicitly to its default value: still the default.
    assert_eq!(entry(&data, "api_rate")["is_default"], true);
    assert_eq!(entry(&data, "transport")["value"], "gh");

    // `config list` agrees with `config get`.
    let get = data_of(&fixture, &["--json", "config", "get", "claim_lease"]);
    assert_eq!(get["value"], entry(&data, "claim_lease")["value"]);

    let human = stdout(&fixture.run(&["config", "list"]));
    let lines: Vec<&str> = human.lines().collect();
    assert_eq!(lines.len(), Config::keys().len(), "{human}");
    assert!(
        lines.contains(&"claim_lease = \"24h\"  # default \"48h\""),
        "{human}"
    );
    assert!(lines.contains(&"max_requests = 7  # default 50"), "{human}");
    assert!(lines.contains(&"lock_wait = \"10s\""), "{human}");
}

#[test]
fn config_list_fails_on_an_invalid_config_like_config_get() {
    let fixture = Fixture::new("config-list-invalid");
    for contents in ["not = [valid", "claim_lease = 'soon'\n", "bogus = 1\n"] {
        fixture.write_config(contents);
        let get = envelope(&fixture.run(&["--json", "config", "get", "claim_lease"]));
        let output = fixture.run(&["--json", "config", "list"]);
        assert_eq!(output.status.code(), Some(1), "{contents}: {output:?}");
        let list = envelope(&output);
        assert_eq!(list["data"], Value::Null, "{contents}");
        assert_eq!(list["error"], get["error"], "{contents}");

        let human = fixture.run(&["config", "list"]);
        assert_eq!(human.status.code(), Some(1), "{contents}: {human:?}");
        assert!(human.stdout.is_empty(), "{contents}: {human:?}");
        assert!(
            String::from_utf8_lossy(&human.stderr).starts_with("error: "),
            "{contents}: {human:?}"
        );
    }
}
