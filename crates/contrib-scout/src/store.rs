//! The shared state: one SQLite file every agent on the machine opens.
//!
//! Two data tables:
//! - `cache`: the last answer GitHub gave for a key (search, issue list,
//!   issue, policy files), so a second agent reads it instead of asking again;
//! - `marks`: what agents concluded about a repository or an issue.
//!
//! A singleton maintenance row records when stale cache entries were last pruned.
//!
//! [`Store::fetch`] is the single-flight: a per-key lock file makes a second
//! process wait for the first one's answer instead of sending its own request.

use crate::model::{Repo, Status, Target};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Starts at 10, above every `user_version` the 0.1 / 0.2 layouts wrote, so a
/// larger number can only mean a newer schema of this layout. Version 1 was
/// this layout before `seen_at`, upgraded in place.
const SCHEMA_VERSION: i64 = 10;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Longer than every cache TTL (the longest, for policy reads, is one day).
const CACHE_RETENTION_MS: i64 = 7 * DAY_MS;

/// A table both 0.1 and 0.2 databases have and this layout never will.
const OLD_LAYOUT_TABLE: &str = "policy_marks";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS cache (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    fetched_at INTEGER NOT NULL   -- unix milliseconds
);
CREATE TABLE IF NOT EXISTS marks (
    repo      TEXT NOT NULL,
    number    INTEGER NOT NULL,   -- 0: the repository itself
    status    TEXT NOT NULL,
    note      TEXT NOT NULL,
    tags      TEXT NOT NULL DEFAULT '[]',   -- JSON array of strings
    agent     TEXT NOT NULL,
    marked_at INTEGER NOT NULL,   -- unix seconds
    seen_at   INTEGER,            -- unix seconds: when the cached issue data was fetched
    PRIMARY KEY (repo, number)
);
";

pub struct Store {
    conn: Connection,
    lock_dir: PathBuf,
}

/// A cached or freshly fetched value.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub value: Value,
    pub fetched_at: DateTime<Utc>,
    /// `true` when no request was sent by this call.
    pub cached: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub target: String,
    pub status: Status,
    pub note: String,
    pub tags: Vec<String>,
    pub agent: String,
    pub marked_at: DateTime<Utc>,
    /// When the data the marking agent read was fetched from GitHub (issue
    /// marks only): an update after it is news to that agent.
    pub seen_at: Option<DateTime<Utc>>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut conn =
            Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(30))?;
        // Checked before anything is written, so an old file stays as it was.
        let old_layout: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [OLD_LAYOUT_TABLE],
            |row| row.get(0),
        )?;
        if old_layout {
            let default = crate::default_db()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "the default".to_owned());
            bail!(
                "{} is a contrib-scout 0.2 (or older) database, which this version does not read: point --db / CONTRIB_SCOUT_DB at a new file, or unset it to use {default}",
                path.display()
            );
        }
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "{} was written by a newer contrib-scout (schema {version}); upgrade this binary",
                path.display()
            );
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        if version < SCHEMA_VERSION {
            // A new file, or this layout at an older version: one writer
            // upgrades it, the others see the result.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(SCHEMA)?;
            let has_seen_at: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('marks') WHERE name = 'seen_at')",
                [],
                |row| row.get(0),
            )?;
            if !has_seen_at {
                tx.execute_batch("ALTER TABLE marks ADD COLUMN seen_at INTEGER")?;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        let mut lock_dir = path.as_os_str().to_owned();
        lock_dir.push(".locks");
        Ok(Self {
            conn,
            lock_dir: lock_dir.into(),
        })
    }

    fn cached(&self, key: &str) -> Result<Option<(Value, i64)>> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT value, fetched_at FROM cache WHERE key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        // A row that no longer parses is treated as missing and refetched.
        Ok(row.and_then(|(text, at)| serde_json::from_str(&text).ok().map(|value| (value, at))))
    }

    /// Returns the cached value for `key` if younger than `ttl` (and not
    /// `refresh`), else calls `fetch` and caches its answer.
    ///
    /// Only one process fetches a key at a time; the others wait on its lock
    /// file and then read what it stored. With `refresh`, a value stored by
    /// another process while this one waited counts as fresh.
    pub fn fetch(
        &self,
        key: &str,
        ttl: Duration,
        refresh: bool,
        fetch: impl FnOnce() -> Result<Value>,
    ) -> Result<Fetched> {
        self.fetch_validated(key, ttl, refresh, |_| true, fetch)
    }

    /// Validate cache hits and writes. A usable partial answer can be
    /// returned to this caller without replacing a complete copy.
    pub fn fetch_validated(
        &self,
        key: &str,
        ttl: Duration,
        refresh: bool,
        valid: impl Fn(&Value) -> bool,
        fetch: impl FnOnce() -> Result<Value>,
    ) -> Result<Fetched> {
        self.fetch_with_meta(key, ttl, refresh, valid, || {
            Ok(Fetched {
                value: fetch()?,
                fetched_at: from_millis(Utc::now().timestamp_millis()),
                cached: false,
            })
        })
    }

    /// A result built from an earlier read expires with that read.
    pub fn fetch_with_meta(
        &self,
        key: &str,
        ttl: Duration,
        refresh: bool,
        valid: impl Fn(&Value) -> bool,
        fetch: impl FnOnce() -> Result<Fetched>,
    ) -> Result<Fetched> {
        let started = Utc::now().timestamp_millis();
        let ttl = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        // With `refresh`, only a value stored after this call began will do.
        let fresh = |at: i64| {
            if refresh {
                at > started
            } else {
                started.saturating_sub(at) < ttl
            }
        };
        let cached = || -> Result<Option<Fetched>> {
            Ok(self
                .cached(key)?
                .filter(|(value, at)| fresh(*at) && valid(value))
                .map(|(value, at)| Fetched {
                    value,
                    fetched_at: from_millis(at),
                    cached: true,
                }))
        };
        if !refresh {
            if let Some(fetched) = cached()? {
                return Ok(fetched);
            }
        }
        let _lock = self.lock(key)?;
        if let Some(fetched) = cached()? {
            return Ok(fetched);
        }
        let fetched = fetch()?;
        if valid(&fetched.value) {
            self.put(key, &fetched.value, fetched.fetched_at)?;
        }
        Ok(fetched)
    }

    /// Also used for data that arrived with a request for a different key.
    pub fn put(&self, key: &str, value: &Value, at: DateTime<Utc>) -> Result<()> {
        let now = Utc::now().timestamp_millis();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO cache (key, value, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, fetched_at = excluded.fetched_at",
            params![key, serde_json::to_string(value)?, at.timestamp_millis()],
        )?;
        // Initialize on a cache write, so opening an existing database for reading
        // never needs a schema migration or a writer lock.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS cache_maintenance (
                id INTEGER PRIMARY KEY CHECK(id = 1), pruned_at INTEGER NOT NULL
            )",
        )?;
        let due = tx.execute(
            "INSERT INTO cache_maintenance (id, pruned_at) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET pruned_at = excluded.pruned_at
             WHERE pruned_at <= ?2",
            params![now, now - DAY_MS],
        )?;
        if due == 1 {
            tx.execute(
                "DELETE FROM cache WHERE fetched_at < ?1",
                [now - CACHE_RETENTION_MS],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// An exclusive lock on `key`, held until the returned file is dropped.
    fn lock(&self, key: &str) -> Result<File> {
        fs::create_dir_all(&self.lock_dir)
            .with_context(|| format!("creating {}", self.lock_dir.display()))?;
        let path = self.lock_dir.join(format!("{:016x}.lock", fnv1a(key)));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(file)
    }

    /// Sets (or replaces) the marks on `targets` in one transaction.
    ///
    /// With `claim_only`, a target that already carries another agent's live
    /// mark, or the caller's own final mark, is left alone; checking and
    /// writing happen under one write lock, so two agents can never both
    /// claim the same target.
    pub fn set_marks(
        &mut self,
        targets: &[Target],
        status: Status,
        note: &str,
        tags: &[String],
        agent: &str,
        claim_only: bool,
    ) -> Result<MarkOutcome> {
        let now = Utc::now().timestamp();
        let tags_json = serde_json::to_string(tags)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut outcome = MarkOutcome::default();
        for target in targets {
            let (repo, number) = columns(target);
            let seen = seen_at(&tx, target, now)?;
            let previous = mark_in(&tx, target)?;
            // A claim never erases a conclusion, not even the caller's own.
            if let Some(own) = previous.as_ref().filter(|m| m.agent == agent) {
                if claim_only && own.status != Status::Wip {
                    outcome.already_marked_by_you.push(own.clone());
                    continue;
                }
            }
            if let Some(previous) = previous.filter(|m| m.agent != agent) {
                if !previous.is_live(now) {
                    // A claim left behind by an agent that stopped: anyone may take it.
                    outcome.took_over_expired.push(previous);
                } else if claim_only {
                    outcome.held_by_others.push(previous);
                    continue;
                } else {
                    outcome.replaced.push(previous);
                }
            }
            tx.execute(
                "INSERT INTO marks (repo, number, status, note, tags, agent, marked_at, seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(repo, number) DO UPDATE SET status = excluded.status,
                   note = excluded.note, tags = excluded.tags, agent = excluded.agent,
                   marked_at = excluded.marked_at, seen_at = excluded.seen_at",
                params![
                    repo,
                    number,
                    status.as_str(),
                    note,
                    tags_json,
                    agent,
                    now,
                    seen
                ],
            )?;
            outcome.marked.push(Mark {
                target: target.to_string(),
                status,
                note: note.to_owned(),
                tags: tags.to_vec(),
                agent: agent.to_owned(),
                marked_at: from_unix(now),
                seen_at: seen.map(from_unix),
            });
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Removes the marks on `targets`, except another agent's live claim (a
    /// claim belongs to its holder until it expires; with no `agent`, every
    /// live claim is another's). Checked and deleted under one write lock.
    pub fn unmark(&mut self, targets: &[Target], agent: &str) -> Result<UnmarkOutcome> {
        let now = Utc::now().timestamp();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut outcome = UnmarkOutcome::default();
        for target in targets {
            let Some(previous) = mark_in(&tx, target)? else {
                continue;
            };
            let others_claim = previous.status == Status::Wip
                && previous.is_live(now)
                && (agent.is_empty() || previous.agent != agent);
            if others_claim {
                outcome.held_by_others.push(previous);
                continue;
            }
            let (repo, number) = columns(target);
            tx.execute(
                "DELETE FROM marks WHERE repo = ?1 AND number = ?2",
                params![repo, number],
            )?;
            outcome.removed.push(previous);
        }
        tx.commit()?;
        Ok(outcome)
    }

    pub fn mark(&self, target: &Target) -> Result<Option<Mark>> {
        mark_in(&self.conn, target)
    }

    /// Every mark, optionally limited to one repository (its own mark and
    /// its issues'), newest first.
    pub fn marks(&self, repo: Option<&Repo>) -> Result<Vec<Mark>> {
        match repo {
            Some(repo) => self.query_marks(
                "SELECT repo, number, status, note, agent, marked_at, tags, seen_at FROM marks
                 WHERE repo = ?1 ORDER BY marked_at DESC, number",
                params![repo.key()],
            ),
            None => self.query_marks(
                "SELECT repo, number, status, note, agent, marked_at, tags, seen_at FROM marks
                 ORDER BY marked_at DESC, repo, number",
                params![],
            ),
        }
    }

    fn query_marks(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Mark>> {
        query_marks(&self.conn, sql, args)
    }
}

/// What [`Store::set_marks`] did.
#[derive(Debug, Default, Serialize)]
pub struct MarkOutcome {
    /// Marks written.
    pub marked: Vec<Mark>,
    /// Other agents' marks that were overwritten.
    pub replaced: Vec<Mark>,
    /// Other agents' marks that stopped a claim (`claim_only`).
    pub held_by_others: Vec<Mark>,
    /// The caller's own final marks that stopped a claim (`claim_only`).
    pub already_marked_by_you: Vec<Mark>,
    /// Other agents' `wip` claims older than [`WIP_TTL_SECS`], taken over.
    pub took_over_expired: Vec<Mark>,
}

/// What [`Store::unmark`] did.
#[derive(Debug, Default, Serialize)]
pub struct UnmarkOutcome {
    /// Marks deleted.
    pub removed: Vec<Mark>,
    /// Other agents' live `wip` claims, left in place.
    pub held_by_others: Vec<Mark>,
}

/// How long a `wip` claim holds. An agent that crashes mid-read must not
/// lock its targets forever; after this, anyone may claim them again.
pub const WIP_TTL_SECS: i64 = 15 * 60;

/// Every printed mark goes through here, so an abandoned claim reads the
/// same everywhere: `"expired": true`.
impl Serialize for Mark {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Shown<'a> {
            target: &'a str,
            status: Status,
            note: &'a str,
            tags: &'a [String],
            agent: &'a str,
            marked_at: DateTime<Utc>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            expired: bool,
        }
        Shown {
            target: &self.target,
            status: self.status,
            note: &self.note,
            tags: &self.tags,
            agent: &self.agent,
            marked_at: self.marked_at,
            expired: !self.is_live(Utc::now().timestamp()),
        }
        .serialize(serializer)
    }
}

impl Mark {
    /// `false` only for a `wip` claim older than [`WIP_TTL_SECS`].
    pub fn is_live(&self, now: i64) -> bool {
        self.status != Status::Wip || now - self.marked_at.timestamp() < WIP_TTL_SECS
    }

    /// Whether others should leave the target out of what they read next.
    pub fn hides(&self, now: i64) -> bool {
        self.status.hides() && self.is_live(now)
    }
}

fn mark_in(conn: &Connection, target: &Target) -> Result<Option<Mark>> {
    let (repo, number) = columns(target);
    Ok(query_marks(
        conn,
        "SELECT repo, number, status, note, agent, marked_at, tags, seen_at FROM marks
         WHERE repo = ?1 AND number = ?2",
        params![repo, number],
    )?
    .pop())
}

fn query_marks(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Mark>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(args, |row| {
        let repo: String = row.get(0)?;
        let number: i64 = row.get(1)?;
        let status: String = row.get(2)?;
        let tags: String = row.get(6)?;
        Ok((
            repo,
            number,
            status,
            row.get(3)?,
            row.get(4)?,
            row.get::<_, i64>(5)?,
            tags,
            row.get::<_, Option<i64>>(7)?,
        ))
    })?;
    let mut marks = Vec::new();
    for row in rows {
        let (repo, number, status, note, agent, at, tags, seen) = row?;
        marks.push(Mark {
            target: if number == 0 {
                repo
            } else {
                format!("{repo}#{number}")
            },
            status: status.parse()?,
            note,
            tags: stored_tags(&tags),
            agent,
            marked_at: from_unix(at),
            seen_at: seen.map(from_unix),
        });
    }
    Ok(marks)
}

/// For an issue: when the oldest cached copy of it an agent could have been
/// served was fetched (its own entry or its repository's issue list, keyed
/// as in `main.rs`), at most `now`. The tool does not know which copy the
/// marker read, and the oldest errs towards showing an update once more
/// rather than hiding one. A copy past its lifetime is not served any more,
/// so it says nothing about what the marker read: then, and when nothing is
/// cached, `now`. `None` for a repository, whose marks are not lifted by
/// updates.
fn seen_at(conn: &Connection, target: &Target, now: i64) -> Result<Option<i64>> {
    let Target::Issue(repo, _) = target else {
        return Ok(None);
    };
    let since = |ttl: std::time::Duration| {
        now.saturating_mul(1000)
            .saturating_sub(i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX))
    };
    let fetched: Option<i64> = conn.query_row(
        "SELECT MIN(fetched_at) FROM cache
         WHERE (key = ?1 AND fetched_at >= ?2) OR (key = ?3 AND fetched_at >= ?4)",
        params![
            format!("issue:{target}"),
            since(crate::ISSUE_TTL),
            format!("issues:{}", repo.key()),
            since(crate::ISSUES_TTL),
        ],
        |row| row.get(0),
    )?;
    Ok(Some(fetched.map_or(now, |millis| (millis / 1000).min(now))))
}

fn columns(target: &Target) -> (String, i64) {
    match target {
        Target::Repo(repo) => (repo.key(), 0),
        Target::Issue(repo, number) => (repo.key(), i64::try_from(*number).unwrap_or(i64::MAX)),
    }
}

fn from_millis(millis: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(millis)
        .single()
        .unwrap_or_default()
}

fn from_unix(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0).single().unwrap_or_default()
}

/// Stable across builds and platforms, unlike `DefaultHasher`.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Tags as they are written now. Marks written before tags were lowercased
/// by Unicode rules kept capitals outside ASCII (`École:x`); read them the
/// way a filter or a new mark spells them, so they are still found.
fn stored_tags(json: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in serde_json::from_str::<Vec<String>>(json).unwrap_or_default() {
        let tag = tag.to_lowercase();
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    fn temp_store(name: &str) -> (Store, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("contrib-scout-test-{name}-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("state.db");
        let _ = fs::remove_file(&path);
        (Store::open(&path).unwrap(), path)
    }

    #[test]
    fn fetch_caches_within_ttl() {
        let (store, _) = temp_store("ttl");
        let calls = Cell::new(0);
        let get = || {
            calls.set(calls.get() + 1);
            Ok(json!({"n": calls.get()}))
        };
        let first = store
            .fetch("k", Duration::from_secs(60), false, get)
            .unwrap();
        assert!(!first.cached);
        let second = store
            .fetch("k", Duration::from_secs(60), false, || unreachable!())
            .unwrap();
        assert!(second.cached);
        assert_eq!(second.value, json!({"n": 1}));
        let refreshed = store
            .fetch("k", Duration::from_secs(60), true, || Ok(json!({"n": 2})))
            .unwrap();
        assert_eq!(refreshed.value, json!({"n": 2}));
        let expired = store
            .fetch("k", Duration::ZERO, false, || Ok(json!({"n": 3})))
            .unwrap();
        assert!(!expired.cached);
    }

    #[test]
    fn repeated_refreshes_prune_on_a_shared_schedule_and_preserve_locks() {
        let (store, path) = temp_store("cache-retention");
        let now = Utc::now().timestamp_millis();
        let stale = now - CACHE_RETENTION_MS - 1000;
        store
            .fetch("hot", Duration::ZERO, false, || Ok(json!(1)))
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO cache (key, value, fetched_at)
                 VALUES ('stale', '1', ?1), ('fresh', '2', ?2)",
                params![stale, now],
            )
            .unwrap();
        let other = Store::open(&path).unwrap();
        let held = other.lock("stale").unwrap();

        // Another process refreshing the same key observes the previous maintenance time.
        other
            .fetch("hot", Duration::ZERO, true, || Ok(json!(2)))
            .unwrap();
        assert!(other.cached("stale").unwrap().is_some());
        store
            .conn
            .execute(
                "UPDATE cache_maintenance SET pruned_at = ?1",
                [now - DAY_MS - 1000],
            )
            .unwrap();
        other
            .fetch("hot", Duration::ZERO, true, || Ok(json!(3)))
            .unwrap();
        assert!(store.cached("stale").unwrap().is_none());
        let fresh = store
            .fetch("fresh", Duration::from_secs(60), false, || unreachable!())
            .unwrap();
        assert!(fresh.cached);
        assert_eq!(fresh.value, json!(2));
        let lock =
            File::open(store.lock_dir.join(format!("{:016x}.lock", fnv1a("stale")))).unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(held);
    }

    #[test]
    fn evidence_partial_refresh_preserves_the_last_complete_copy() {
        let (store, _) = temp_store("partial-refresh");
        let ttl = Duration::from_secs(60);
        let first = store
            .fetch("k", ttl, false, || Ok(json!({"complete":true})))
            .unwrap();
        let partial = store
            .fetch_validated(
                "k",
                ttl,
                true,
                |v| v["complete"] == true,
                || Ok(json!({"complete":false})),
            )
            .unwrap();
        assert_eq!(partial.value["complete"], false);
        let old = store.fetch("k", ttl, false, || unreachable!()).unwrap();
        assert_eq!(old.value, first.value);
        assert_eq!(old.fetched_at, first.fetched_at);
    }

    #[test]
    fn failed_fetch_keeps_old_value() {
        let (store, _) = temp_store("fail");
        store
            .fetch("k", Duration::ZERO, false, || Ok(json!(1)))
            .unwrap();
        assert!(store
            .fetch("k", Duration::ZERO, false, || bail!("offline"))
            .is_err());
        let again = store
            .fetch("k", Duration::from_secs(60), false, || unreachable!())
            .unwrap();
        assert_eq!(again.value, json!(1));
    }

    #[test]
    fn older_tags_read_as_they_are_written_now() {
        let (mut store, _) = temp_store("legacy-tags");
        let repo: Target = "a/b".parse().unwrap();
        // As an older version stored them: only ASCII was lowercased.
        store
            .set_marks(
                std::slice::from_ref(&repo),
                Status::Info,
                "note",
                &["École:x".into(), "école:x".into(), "ai:banned".into()],
                "x",
                false,
            )
            .unwrap();
        let expected = vec!["école:x".to_owned(), "ai:banned".to_owned()];
        assert_eq!(store.mark(&repo).unwrap().unwrap().tags, expected);
        assert_eq!(store.marks(None).unwrap()[0].tags, expected);
    }

    #[test]
    fn marks_round_trip() {
        let (mut store, _) = temp_store("marks");
        let repo: Target = "A/B".parse().unwrap();
        let issue: Target = "a/b#7".parse().unwrap();
        store
            .set_marks(
                std::slice::from_ref(&repo),
                Status::Skip,
                "no AI PRs",
                &["ai:banned".into()],
                "x",
                false,
            )
            .unwrap();
        store
            .set_marks(
                std::slice::from_ref(&issue),
                Status::Shortlist,
                "small fix",
                &[],
                "y",
                false,
            )
            .unwrap();
        let repo_mark = store.mark(&repo).unwrap().unwrap();
        assert_eq!(
            (repo_mark.status, repo_mark.tags),
            (Status::Skip, vec!["ai:banned".to_owned()])
        );
        // Newest first, also for one repository.
        store
            .conn
            .execute(
                "UPDATE marks SET marked_at = marked_at - 10 WHERE number = 0",
                [],
            )
            .unwrap();
        let all = store.marks(Some(&"a/b".parse().unwrap())).unwrap();
        assert_eq!(
            all.iter().map(|m| m.target.as_str()).collect::<Vec<_>>(),
            ["a/b#7", "a/b"]
        );
        store
            .set_marks(
                std::slice::from_ref(&issue),
                Status::Skip,
                "taken",
                &[],
                "z",
                false,
            )
            .unwrap();
        assert_eq!(store.mark(&issue).unwrap().unwrap().agent, "z");
        // A claim never takes another agent's mark, and says whose it is.
        let claim = store
            .set_marks(
                std::slice::from_ref(&issue),
                Status::Wip,
                "",
                &[],
                "w",
                true,
            )
            .unwrap();
        assert!(claim.marked.is_empty());
        assert_eq!(claim.held_by_others[0].agent, "z");
        // The owner's claim keeps its own conclusion; a final mark over
        // another's is reported.
        assert_eq!(
            store
                .set_marks(
                    std::slice::from_ref(&issue),
                    Status::Wip,
                    "",
                    &[],
                    "z",
                    true
                )
                .unwrap()
                .already_marked_by_you
                .len(),
            1
        );
        let over = store
            .set_marks(
                std::slice::from_ref(&issue),
                Status::Skip,
                "taken",
                &[],
                "w",
                false,
            )
            .unwrap();
        assert_eq!(over.replaced[0].agent, "z");
        // Another agent's final mark may be removed; it is reported.
        let removed = store.unmark(&[issue.clone(), issue.clone()], "").unwrap();
        assert_eq!(removed.removed.len(), 1);
        assert_eq!(
            (
                removed.removed[0].agent.as_str(),
                removed.removed[0].note.as_str()
            ),
            ("w", "taken")
        );
        assert!(store.mark(&issue).unwrap().is_none());
    }

    #[test]
    fn old_layouts_are_refused_and_left_alone() {
        for (name, version) in [("v01", 1), ("v02", 3)] {
            let (_, path) = temp_store(name);
            fs::remove_file(&path).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE policy_marks (repo TEXT); CREATE TABLE meta (k TEXT);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            drop(conn);
            let error = Store::open(&path).err().unwrap().to_string();
            assert!(
                error.contains("is a contrib-scout 0.2 (or older) database"),
                "{error}"
            );
            let conn = Connection::open(&path).unwrap();
            let tables: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tables, 2, "nothing added to the old file");
        }
        let (store, path) = temp_store("newer");
        store
            .conn
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(store);
        let error = Store::open(&path).err().unwrap().to_string();
        assert!(error.contains("newer contrib-scout"), "{error}");
    }

    #[test]
    fn opening_an_up_to_date_file_takes_no_write_lock() {
        let (store, path) = temp_store("readers");
        drop(store);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let read = Store::open(&path).and_then(|s| s.marks(None));
            let _ = send.send(read.map(|m| m.len()).map_err(|e| e.to_string()));
        });
        // Store::open waits up to 30 s for a lock; a regression fails here fast.
        let read = receive
            .recv_timeout(Duration::from_secs(5))
            .expect("open waited behind a writer");
        assert_eq!(read.unwrap(), 0);
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn version_one_layout_is_upgraded_in_place() {
        let (_, path) = temp_store("v1-layout");
        fs::remove_file(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, fetched_at INTEGER NOT NULL);
             CREATE TABLE marks (repo TEXT NOT NULL, number INTEGER NOT NULL, status TEXT NOT NULL,
               note TEXT NOT NULL, tags TEXT NOT NULL DEFAULT '[]', agent TEXT NOT NULL,
               marked_at INTEGER NOT NULL, PRIMARY KEY (repo, number));
             INSERT INTO marks VALUES ('o/r', 4, 'skip', 'kept', '[]', 'a', 1000);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(conn);
        let store = Store::open(&path).unwrap();
        let version: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let mark = store.mark(&"o/r#4".parse().unwrap()).unwrap().unwrap();
        assert_eq!((mark.note.as_str(), mark.agent.as_str()), ("kept", "a"));
        assert_eq!(mark.seen_at, None, "seen_at added, empty for old marks");
        drop(store);
        // Opening again changes nothing.
        assert!(Store::open(&path).is_ok());
    }

    #[test]
    fn stale_unmark_keeps_the_new_holders_claim() {
        let (mut store, _) = temp_store("stale-unmark");
        let issue: Target = "o/r#1".parse().unwrap();
        let one = std::slice::from_ref(&issue);
        store
            .set_marks(one, Status::Wip, "", &[], "a", true)
            .unwrap();
        store
            .conn
            .execute("UPDATE marks SET marked_at = marked_at - 901", [])
            .unwrap();
        let taken = store
            .set_marks(one, Status::Wip, "", &[], "b", true)
            .unwrap();
        assert_eq!(taken.took_over_expired[0].agent, "a");
        // Agent a cleans up its (lost) claim: b's live claim stays.
        let out = store.unmark(one, "a").unwrap();
        assert!(out.removed.is_empty());
        assert_eq!(out.held_by_others[0].agent, "b");
        assert!(store.unmark(one, "").unwrap().removed.is_empty(), "no name");
        let third = store
            .set_marks(one, Status::Wip, "", &[], "c", true)
            .unwrap();
        assert!(third.marked.is_empty(), "still b's");
        // The holder removes its own claim.
        assert_eq!(store.unmark(one, "b").unwrap().removed[0].agent, "b");
        assert!(store.mark(&issue).unwrap().is_none());
    }

    #[test]
    fn claim_never_erases_a_conclusion() {
        let (mut store, _) = temp_store("own-claim");
        let issue: Target = "o/r#1".parse().unwrap();
        let one = std::slice::from_ref(&issue);
        store
            .set_marks(one, Status::Skip, "assigned", &[], "a", false)
            .unwrap();
        // Agent a's own conclusion survives a claim by a.
        let own = store
            .set_marks(one, Status::Wip, "", &[], "a", true)
            .unwrap();
        assert!(own.marked.is_empty());
        assert_eq!(own.already_marked_by_you[0].note, "assigned");
        let kept = store.mark(&issue).unwrap().unwrap();
        assert_eq!(
            (kept.status, kept.note.as_str()),
            (Status::Skip, "assigned")
        );
        // Another agent is still told whose mark holds it.
        let other = store
            .set_marks(one, Status::Wip, "", &[], "b", true)
            .unwrap();
        assert!(other.marked.is_empty() && other.already_marked_by_you.is_empty());
        assert_eq!(other.held_by_others[0].agent, "a");
        // A new final mark still revises the conclusion.
        store
            .set_marks(one, Status::Shortlist, "freed", &[], "a", false)
            .unwrap();
        assert_eq!(
            store.mark(&issue).unwrap().unwrap().status,
            Status::Shortlist
        );
        // Re-claiming one's own live wip refreshes it.
        let wip: Target = "o/r#2".parse().unwrap();
        let wip_one = std::slice::from_ref(&wip);
        store
            .set_marks(wip_one, Status::Wip, "", &[], "a", true)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE marks SET marked_at = marked_at - 60 WHERE number = 2",
                [],
            )
            .unwrap();
        let again = store
            .set_marks(wip_one, Status::Wip, "", &[], "a", true)
            .unwrap();
        assert_eq!(again.marked.len(), 1);
        let refreshed = store.mark(&wip).unwrap().unwrap().marked_at.timestamp();
        assert!(Utc::now().timestamp() - refreshed < 60);
    }

    #[test]
    fn single_flight_across_handles() {
        let (_, path) = temp_store("flight");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                let calls = calls.clone();
                std::thread::spawn(move || {
                    let store = Store::open(&path).unwrap();
                    store
                        .fetch("shared", Duration::from_secs(60), false, || {
                            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(200));
                            Ok(json!("v"))
                        })
                        .unwrap()
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap().value, json!("v"));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn expired_wip_can_be_taken_over() {
        let (mut store, _) = temp_store("expiry");
        let fresh: Target = "o/r#1".parse().unwrap();
        let stale: Target = "o/r#2".parse().unwrap();
        store
            .set_marks(
                &[fresh.clone(), stale.clone()],
                Status::Wip,
                "",
                &[],
                "a",
                true,
            )
            .unwrap();
        // Age one claim past the TTL, as if agent a crashed long ago.
        store
            .conn
            .execute(
                "UPDATE marks SET marked_at = marked_at - ?1 WHERE number = 2",
                [WIP_TTL_SECS + 1],
            )
            .unwrap();
        let now = Utc::now().timestamp();
        assert!(store.mark(&fresh).unwrap().unwrap().is_live(now));
        assert!(!store.mark(&stale).unwrap().unwrap().hides(now));

        let claim = store
            .set_marks(
                &[fresh.clone(), stale.clone()],
                Status::Wip,
                "",
                &[],
                "b",
                true,
            )
            .unwrap();
        assert_eq!(claim.marked.len(), 1);
        assert_eq!(claim.marked[0].target, "o/r#2");
        assert_eq!(claim.held_by_others[0].target, "o/r#1");
        assert_eq!(claim.took_over_expired[0].agent, "a");
        assert_eq!(store.mark(&stale).unwrap().unwrap().agent, "b");
    }
}
