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
    let count = |prefix: &str| {
        std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(&format!("scout.db.{prefix}")) && name.ends_with(".lock")
            })
            .count() as u64
    };
    for i in 0..500 {
        let guard = store
            .lock_flight(
                &format!("flight:https://api.github.com/repos/o/r/issues/{i}"),
                Duration::ZERO,
            )
            .unwrap();
        assert!(guard.is_some());
        // Syncs of 50 repositories, each taken ten times.
        let guard = store
            .lock_scope(&format!("sync o/r{}", i % 50), Duration::ZERO)
            .unwrap();
        assert!(guard.is_some());
    }
    let flights = count("flight-");
    assert!(
        flights > 1 && flights <= SCOPE_LOCK_SLOTS,
        "{flights} flight lock files"
    );
    // One file per repository ever synced.
    assert_eq!(count("sync-"), 50);
    // The pooled files older binaries share, and their markers.
    let markers = count("scope-new-");
    let shared = count("scope-") - markers;
    assert!(
        shared > 1 && shared <= SCOPE_LOCK_SLOTS,
        "{shared} shared lock files"
    );
    assert!(markers <= SCOPE_LOCK_SLOTS, "{markers} marker files");

    // Two flight keys in one slot serialize: the second waits for the first.
    let a = "flight:a";
    let b = (0..)
        .map(|i| format!("flight:b{i}"))
        .find(|b| scope_slot(b) == scope_slot(a))
        .unwrap();
    let other = Store::open(dir.join("scout.db")).unwrap();
    let held = store.lock_flight(a, Duration::ZERO).unwrap();
    assert!(held.is_some());
    assert!(other.lock_flight(&b, Duration::ZERO).unwrap().is_none());
    drop(held);
    assert!(other.lock_flight(&b, Duration::ZERO).unwrap().is_some());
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

/// A database exactly as v0.3 left it: [`schema::V1`] to [`schema::V3`] applied.
fn v3_database(path: &std::path::Path) {
    v2_database(path);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(schema::V3).unwrap();
    conn.execute(
        "UPDATE meta SET value = '3' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 3).unwrap();
}

#[test]
fn v3_database_upgrades_in_place_and_gains_repo_marks() {
    use contrib_scout_core::repo_marks::{RepoMark, RepoVerdict};
    let path = temp_db("v3-upgrade");
    v3_database(&path);
    let now = chrono::Utc::now();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO tracked_repos (repo, added_by, added_at) VALUES ('o/r', 'a1', ?1)",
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
    // Existing rows survive; the new table starts empty and works.
    assert_eq!(store.tracked_repos().unwrap().len(), 1);
    assert!(store.repo_marks(None).unwrap().0.is_empty());
    let mark = RepoMark::new(
        "o/r".parse().unwrap(),
        RepoVerdict::Good,
        "responsive maintainers",
        &"a1".parse().unwrap(),
        now,
    )
    .unwrap();
    store.put_repo_mark(&mark).unwrap();
    drop(store);

    let reopened = Store::open(&path).unwrap();
    assert_eq!(
        reopened.schema_version().unwrap() as usize,
        schema::MIGRATIONS.len()
    );
    assert_eq!(
        reopened.repo_mark(&"o/r".parse().unwrap()).unwrap(),
        Some(mark)
    );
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

#[test]
fn scopes_sharing_a_slot_lock_independently_and_one_scope_excludes_itself() {
    use contrib_scout_core::store::scope_slot;
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "scope-exact-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    let a = "sync a/a";
    let b = (0..)
        .map(|i| format!("sync b/b{i}"))
        .find(|b| scope_slot(b) == scope_slot(a))
        .unwrap();
    let one = Store::open(dir.join("scout.db")).unwrap();
    let two = Store::open(dir.join("scout.db")).unwrap();
    let held_a = one.lock_scope(a, Duration::ZERO).unwrap();
    assert!(held_a.is_some());
    // Same pool slot, different scope: not blocked.
    let held_b = two.lock_scope(&b, Duration::ZERO).unwrap();
    assert!(held_b.is_some());
    // Same scope: blocked until released, from either handle.
    assert!(two.lock_scope(a, Duration::ZERO).unwrap().is_none());
    assert!(one.lock_scope(&b, Duration::ZERO).unwrap().is_none());
    drop(held_a);
    assert!(two.lock_scope(a, Duration::ZERO).unwrap().is_some());
    drop(held_b);
}

#[test]
fn a_scope_has_at_most_one_holder_across_racing_handles() {
    use contrib_scout_core::store::scope_slot;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let db = temp_db("scope-race");
    // Two scopes that share a pooled slot, and one that does not.
    let a = "sync a/a".to_string();
    let b = (0..)
        .map(|i| format!("sync b/b{i}"))
        .find(|b| scope_slot(b) == scope_slot(&a))
        .unwrap();
    let c = (0..)
        .map(|i| format!("sync c/c{i}"))
        .find(|c| scope_slot(c) != scope_slot(&a))
        .unwrap();
    let scopes = Arc::new([a, b, c]);
    let holders: Arc<[AtomicUsize; 3]> = Arc::new(Default::default());
    let acquired: Arc<[AtomicUsize; 3]> = Arc::new(Default::default());
    // Opened up front: concurrent first opens of one database can fail on
    // the WAL switch, which is not what this test is about.
    let stores: Vec<Store> = (0..9).map(|_| Store::open(&db).unwrap()).collect();
    let threads: Vec<_> = stores
        .into_iter()
        .enumerate()
        .map(|(t, store)| {
            let (scopes, holders, acquired) = (
                Arc::clone(&scopes),
                Arc::clone(&holders),
                Arc::clone(&acquired),
            );
            std::thread::spawn(move || {
                let which = t % 3;
                for _ in 0..40 {
                    if let Some(lock) = store.lock_scope(&scopes[which], Duration::ZERO).unwrap() {
                        let before = holders[which].fetch_add(1, Ordering::SeqCst);
                        assert_eq!(before, 0, "two holders of {}", scopes[which]);
                        acquired[which].fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(1));
                        holders[which].fetch_sub(1, Ordering::SeqCst);
                        drop(lock);
                    }
                    std::thread::yield_now();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    for (scope, count) in scopes.iter().zip(acquired.iter()) {
        assert!(count.load(Ordering::SeqCst) > 0, "{scope} never acquired");
    }
}

/// Polls `done` for up to two seconds.
fn eventually(mut done: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn a_scope_takes_its_shared_file_once_another_scope_lets_go() {
    use contrib_scout_core::store::scope_slot;
    use fs2::FileExt;
    let db = temp_db("scope-watch");
    let same_slot = |prefix: &str| {
        (0..)
            .map(|i| format!("sync {prefix}/r{i}"))
            .find(|scope| scope_slot(scope) == scope_slot("sync t/t"))
            .unwrap()
    };
    let (s, k) = (same_slot("s"), same_slot("k"));
    let (g, h, other) = (
        Store::open(&db).unwrap(),
        Store::open(&db).unwrap(),
        Store::open(&db).unwrap(),
    );
    let mut name = g.path().unwrap().as_os_str().to_owned();
    name.push(format!(".scope-{:02}.lock", scope_slot(&s)));
    // An older binary's view: is the shared file free right now?
    let older_could_lock = |file: &std::fs::File| {
        let free = file.try_lock_exclusive().is_ok();
        if free {
            FileExt::unlock(file).unwrap();
        }
        free
    };

    let held_t = g.lock_scope("sync t/t", Duration::ZERO).unwrap();
    assert!(held_t.is_some());
    let shared = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&name)
        .unwrap();
    assert!(!older_could_lock(&shared));
    // Another scope holds the shared file: `s` is acquired without it...
    let held_s = h.lock_scope(&s, Duration::ZERO).unwrap();
    assert!(held_s.is_some());
    // ...and takes it once `t` is done, so older binaries stay out.
    drop(held_t);
    assert!(
        eventually(|| !older_could_lock(&shared)),
        "shared file not taken over"
    );
    // Once recorded, a third scope of the slot sees a newer holder and proceeds.
    let mut held_k = None;
    assert!(eventually(|| {
        held_k = other.lock_scope(&k, Duration::ZERO).unwrap();
        held_k.is_some()
    }));
    assert!(!older_could_lock(&shared));
    drop(held_s);
    drop(held_k);
    assert!(eventually(|| older_could_lock(&shared)));
}
