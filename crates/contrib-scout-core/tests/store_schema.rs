use contrib_scout_core::store::{schema, Store};
use std::time::Duration;

#[test]
fn migration_creates_every_table() {
    let store = Store::memory().unwrap();
    assert_eq!(
        store.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    let tables = store.tables().unwrap();
    let mut expected: Vec<String> = schema::TABLES.iter().map(|t| t.to_string()).collect();
    expected.sort();
    assert_eq!(tables, expected);
}

#[test]
fn file_store_reopens_without_remigrating() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "schema-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    let path = dir.join("nested").join("scout.db");
    let first = Store::open(&path).unwrap();
    assert_eq!(
        first.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    assert!(first.path().is_some());
    let guard = first
        .lock_scope("https://api.github.com/x", Duration::ZERO)
        .unwrap();
    assert!(guard.is_some());
    // A second handle in the same process uses a separate file handle, so the lock is contended.
    let second = Store::open(&path).unwrap();
    assert_eq!(
        second.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    assert!(second
        .lock_scope("https://api.github.com/x", Duration::from_millis(50))
        .unwrap()
        .is_none());
    drop(guard);
    assert!(second
        .lock_scope("https://api.github.com/x", Duration::ZERO)
        .unwrap()
        .is_some());
}

#[test]
fn scope_locks_share_a_fixed_pool_of_files() {
    use contrib_scout_core::store::{scope_slot, SCOPE_LOCK_SLOTS};
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "scope-pool-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    let store = Store::open(dir.join("scout.db")).unwrap();
    for i in 0..500 {
        let guard = store
            .lock_scope(
                &format!("flight:https://api.github.com/repos/o/r/issues/{i}"),
                Duration::ZERO,
            )
            .unwrap();
        assert!(guard.is_some());
    }
    let locks = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".lock"))
        .count();
    assert!(
        locks > 1 && locks as u64 <= SCOPE_LOCK_SLOTS,
        "{locks} lock files"
    );

    // Two scopes in one slot serialize: the second waits for the first.
    let a = "flight:a";
    let b = (0..)
        .map(|i| format!("flight:b{i}"))
        .find(|b| scope_slot(b) == scope_slot(a))
        .unwrap();
    let other = Store::open(dir.join("scout.db")).unwrap();
    let held = store.lock_scope(a, Duration::ZERO).unwrap();
    assert!(held.is_some());
    assert!(other.lock_scope(&b, Duration::ZERO).unwrap().is_none());
    drop(held);
    assert!(other.lock_scope(&b, Duration::ZERO).unwrap().is_some());
}

fn temp_db(name: &str) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{name}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("scout.db")
}

/// A database exactly as v0.1.0 left it: only [`schema::V1`] applied.
fn v1_database(path: &std::path::Path, rows: &[(&str, &str, i64, &str)]) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(schema::V1).unwrap();
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('schema_version', '1')",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 1).unwrap();
    for (issue, agent, lease_until, status) in rows {
        conn.execute(
            "INSERT INTO claims (issue_ref, agent_id, claimed_at, lease_until, status, branch, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'fix-1', ?3)",
            rusqlite::params![issue, agent, lease_until - 3600, lease_until, status],
        )
        .unwrap();
    }
}

#[test]
fn v1_database_upgrades_in_place_and_keeps_claims() {
    use contrib_scout_core::models::{ClaimOutcome, ClaimStatus};
    let path = temp_db("v1-upgrade");
    let now = chrono::Utc::now();
    let live = now.timestamp() + 86_400;
    v1_database(
        &path,
        &[
            ("o/r#1", "a1", live, "active"),
            ("o/r#2", "a2", now.timestamp() - 10, "released"),
        ],
    );

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    let mut expected: Vec<String> = schema::TABLES.iter().map(|t| t.to_string()).collect();
    expected.sort();
    assert_eq!(store.tables().unwrap(), expected);

    // The old claim reads as before; it has no PR.
    let issue = "o/r#1".parse().unwrap();
    let claim = store.active_claim(&issue, now).unwrap().unwrap();
    assert_eq!(claim.agent.as_str(), "a1");
    assert_eq!(claim.status, ClaimStatus::Active);
    assert_eq!(claim.branch.as_deref(), Some("fix-1"));
    assert_eq!(claim.pr_url, None);
    assert_eq!(claim.lease_until.timestamp(), live);
    assert_eq!(
        store.claims(None, now).unwrap(),
        std::slice::from_ref(&claim)
    );
    let released = store
        .claims_by_status(None, &ClaimStatus::Released, now)
        .unwrap();
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].agent.as_str(), "a2");

    // The upgraded claim can be submitted, and still blocks another agent.
    let agent = "a1".parse().unwrap();
    let lease = now + chrono::TimeDelta::days(2);
    let pr = "https://github.com/o/r/pull/3";
    let submitted = store
        .submit_claim(&issue, &agent, now, lease, pr)
        .unwrap()
        .unwrap();
    assert_eq!(submitted.status, ClaimStatus::Submitted);
    assert!(matches!(
        store
            .claim_issue(&issue, &"a2".parse().unwrap(), now, lease, None)
            .unwrap(),
        ClaimOutcome::HeldByOther { .. }
    ));
    drop(store);

    // `meta` and `user_version` both record the current version; reopening runs nothing again.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let meta: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(meta, schema::MIGRATIONS.len().to_string());
    // The widened unique index rejects a second live row, whatever its status.
    for status in ["active", "submitted"] {
        let error = conn
            .execute(
                "INSERT INTO claims (issue_ref, agent_id, claimed_at, lease_until, status, updated_at)
                 VALUES ('O/R#1', 'a3', 0, ?1, ?2, 0)",
                rusqlite::params![live, status],
            )
            .unwrap_err();
        assert!(error.to_string().contains("UNIQUE"), "{status}: {error}");
    }
    drop(conn);
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    assert_eq!(
        reopened
            .active_claim(&issue, now)
            .unwrap()
            .unwrap()
            .pr_url
            .as_deref(),
        Some(pr)
    );
}

/// A database exactly as v0.2 left it: [`schema::V1`] and [`schema::V2`] applied.
fn v2_database(path: &std::path::Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(schema::V1).unwrap();
    conn.execute_batch(schema::V2).unwrap();
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('schema_version', '2')",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
}

#[test]
fn v2_database_upgrades_in_place_and_gains_shared_pauses() {
    use contrib_scout_core::coordinator::{QuotaSnapshot, Resource};
    let path = temp_db("v2-upgrade");
    v2_database(&path);
    let now = chrono::Utc::now();
    let reset = now.timestamp() + 1800;
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO quota (resource, limit_total, remaining, reset_at, observed_at)
             VALUES ('core', 5000, 4321, ?1, ?2)",
            rusqlite::params![reset, now.timestamp()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO request_log (at, resource, agent_id, status) VALUES (?1, 'core', 'a1', 200)",
            rusqlite::params![now.timestamp()],
        )
        .unwrap();
    }

    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    let mut expected: Vec<String> = schema::TABLES.iter().map(|t| t.to_string()).collect();
    expected.sort();
    assert_eq!(store.tables().unwrap(), expected);

    // Existing quota and request-log rows survive unchanged.
    let snapshot = store.quota(Resource::Core).unwrap().unwrap();
    assert_eq!(
        snapshot,
        QuotaSnapshot {
            resource: Resource::Core,
            limit: 5000,
            remaining: 4321,
            reset_at: chrono::DateTime::from_timestamp(reset, 0).unwrap(),
            observed_at: chrono::DateTime::from_timestamp(now.timestamp(), 0).unwrap(),
        }
    );
    assert_eq!(
        store
            .requests_since(None, now - chrono::TimeDelta::minutes(1))
            .unwrap(),
        1
    );

    // The new table starts empty and works.
    assert!(store.rate_pauses(now).unwrap().is_empty());
    store
        .record_pause(
            Resource::Search,
            now + chrono::TimeDelta::seconds(30),
            429,
            now,
        )
        .unwrap();
    assert_eq!(
        store
            .rate_pause(Resource::Search, now)
            .unwrap()
            .unwrap()
            .status,
        429
    );
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let meta: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(meta, schema::MIGRATIONS.len().to_string());
    drop(conn);
    // Reopening runs nothing again and keeps the pause.
    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    assert_eq!(reopened.rate_pauses(now).unwrap().len(), 1);
}

#[test]
fn newer_schema_is_rejected() {
    let path = temp_db("newer-schema");
    drop(Store::open(&path).unwrap());
    let newer = schema::MIGRATIONS.len() + 1;
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", newer as i64)
        .unwrap();
    drop(conn);
    let error = Store::open(&path)
        .err()
        .expect("a newer schema must be refused");
    assert!(
        error.to_string().contains(&format!(
            "database schema version {newer} is newer than supported version {}",
            schema::MIGRATIONS.len()
        )),
        "{error:#}"
    );
}
