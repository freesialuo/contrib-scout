//! The single SQLite database every agent shares (§6, §9).
//!
//! Adapted from dwave `wave-core/src/store.rs`: WAL, `busy_timeout`,
//! forward-only migrations in one IMMEDIATE transaction, and `fs2` file locks.
//! Domain methods live in one file per domain (`policy.rs`, `repos.rs`,
//! `issues.rs`, `claims.rs`, `quota.rs`, `cache.rs`) as `impl Store` blocks.

pub mod cache;
pub mod claims;
pub mod issue_marks;
pub mod issues;
pub mod policy;
pub mod quota;
pub mod repo_marks;
pub mod repos;
pub mod schema;
pub mod tracked;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use rusqlite::{params, Connection, TransactionBehavior};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub use cache::{CacheStats, CachedResponse, DiscoverRun, PruneStats};
pub use issues::{IssueFilter, SaveStats, SyncState};
pub use policy::{CachedPolicyFile, POLICY_SNAPSHOT_PATH};
pub use tracked::TrackedRepo;

/// Services share one connection per process.
pub type SharedStore = Arc<Mutex<Store>>;

pub struct Store {
    pub(crate) conn: Connection,
    path: Option<PathBuf>,
}

/// A cached value with the time it was fetched.
#[derive(Clone, Debug, PartialEq)]
pub struct Cached<T> {
    pub data: T,
    pub fetched_at: DateTime<Utc>,
}

/// Held for the duration of a scoped critical section; released on drop.
pub struct ScopeLock {
    /// The scope's own file, or its pooled flight file.
    own: Option<File>,
    /// The pooled file older binaries lock, and its marker (see
    /// [`Store::lock_scope`]).
    legacy: Option<Legacy>,
    /// Takes `legacy` once it frees up, if it was busy at first.
    watch: Option<(mpsc::Sender<()>, thread::JoinHandle<Option<Legacy>>)>,
}

/// `<db>.scope-NN.lock` and `<db>.scope-new-NN.lock`, both held exclusively.
struct Legacy {
    file: File,
    marker: File,
}

impl Drop for ScopeLock {
    /// The marker goes before the legacy file, so a held marker always means
    /// a newer binary holds the legacy file.
    fn drop(&mut self) {
        if let Some((stop, watch)) = self.watch.take() {
            drop(stop);
            self.legacy = self.legacy.take().or(watch.join().ok().flatten());
        }
        let legacy = self.legacy.take();
        let files = legacy.map(|legacy| [legacy.marker, legacy.file]);
        for file in files.into_iter().flatten().chain(self.own.take()) {
            let _ = FileExt::unlock(&file);
        }
    }
}

impl Store {
    /// Opens (creating if needed) and migrates. `:memory:` opens an in-memory store.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path == Path::new(":memory:") {
            return Self::memory();
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create database directory {}", parent.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("open database {}", path.display()))?;
        let path = path.canonicalize().context("resolve database path")?;
        Self::initialize(conn, Some(path))
    }

    pub fn memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?, None)
    }

    pub fn shared(self) -> SharedStore {
        Arc::new(Mutex::new(self))
    }

    /// The canonical database path; `None` for in-memory stores.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn initialize(mut conn: Connection, path: Option<PathBuf>) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        if path.is_some() {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        let migrations = schema::MIGRATIONS;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let version = version as usize;
        if version > migrations.len() {
            bail!(
                "database schema version {version} is newer than supported version {}",
                migrations.len()
            );
        }
        for (index, migration) in migrations.iter().enumerate().skip(version) {
            let next = index + 1;
            tx.execute_batch(migration)
                .with_context(|| format!("migrate database to schema version {next}"))?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![next.to_string()],
            )?;
            tx.pragma_update(None, "user_version", i64::try_from(next)?)?;
        }
        tx.commit()?;
        Ok(Self { conn, path })
    }

    /// Current schema version (`PRAGMA user_version`).
    pub fn schema_version(&self) -> Result<u32> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    /// Names of all user tables, sorted.
    pub fn tables(&self) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?;
        let names = statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(names)
    }

    /// Cross-process exclusive lock on `scope`, for long critical sections
    /// such as a repository sync (`sync <owner>/<name>`). Returns `Ok(None)`
    /// if not acquired within `max_wait`. In-memory stores always succeed.
    ///
    /// Each scope has its own file, `<db>.sync-<FNV-1a hex>.lock`, created on
    /// first use, so unrelated scopes never wait for each other. The files are
    /// not removed (deleting a lock file others may have open is racy), so
    /// there is one per repository ever synced. Commit b1cd62d pooled lock
    /// files because single-flight made one per URL ever fetched; repositories
    /// are far fewer, and each synced one already keeps its issues in the
    /// database. Single-flight keys use [`Store::lock_flight`].
    ///
    /// Older binaries (v0.2.0 and before) lock only the pooled
    /// `<db>.scope-NN.lock` ([`scope_slot`]), shared by unrelated scopes. To
    /// keep them out, a holder also takes that file when it is free, plus an
    /// exclusive marker `<db>.scope-new-NN.lock` (released first, so a held
    /// marker always means a newer binary holds the pooled file). When the
    /// pooled file is busy, the marker tells who has it:
    /// - a newer binary, with another scope (this one's file was free): the
    ///   lock is acquired without the pooled file, and a thread takes it once
    ///   it frees up (polling, like older binaries). Until the thread has it,
    ///   an older binary waiting for the file may win that race and sync the
    ///   same scope alongside; once the thread has it, older binaries are kept
    ///   out. If no thread can be started, the lock goes on without it.
    /// - possibly an older binary with this very scope (or, for an instant, a
    ///   newer binary between taking or releasing the file and its marker):
    ///   the attempt fails and is retried until `max_wait`, as older binaries
    ///   do. With a `max_wait` of zero that instant can fail a single attempt.
    pub fn lock_scope(&self, scope: &str, max_wait: Duration) -> Result<Option<ScopeLock>> {
        let Some(db) = &self.path else {
            return Ok(Some(ScopeLock::unlocked()));
        };
        let own = sibling(db, &format!(".sync-{:016x}.lock", fnv1a(scope.as_bytes())));
        let slot = scope_slot(scope);
        let file = sibling(db, &format!(".scope-{slot:02}.lock"));
        let marker = sibling(db, &format!(".scope-new-{slot:02}.lock"));
        let start = Instant::now();
        loop {
            let own = open_lock(&own)?;
            if try_lock(&own, false)? {
                let mut lock = ScopeLock::unlocked();
                lock.own = Some(own);
                if let Some(legacy) = take_legacy(&file, &marker)? {
                    lock.legacy = Some(legacy);
                    return Ok(Some(lock));
                }
                // A held marker: a newer binary holds the pooled file.
                let probe = open_lock(&marker)?;
                if !try_lock(&probe, true)? {
                    lock.watch = watch_legacy(file, marker);
                    return Ok(Some(lock));
                }
                unlock(&probe)?;
                drop(lock); // releases `own`
            }
            if !wait_more(start, max_wait) {
                return Ok(None);
            }
        }
    }

    /// Cross-process lock on a single-flight key (§9), held for one request.
    /// Returns `Ok(None)` if not acquired within `max_wait`. In-memory stores
    /// always succeed.
    ///
    /// Keys map onto a fixed pool of [`SCOPE_LOCK_SLOTS`] sibling files
    /// (`<db>.flight-NN.lock`, by [`scope_slot`]), so lock files do not pile
    /// up with every URL ever fetched; [`Store::lock_scope`] never uses these
    /// files. Two keys may share a file: the second then waits for the
    /// first's request and may run out of `max_wait` (the gateway then serves
    /// its cached copy, if any). Callers never hold one flight lock while
    /// taking another, so sharing cannot deadlock.
    ///
    /// Older binaries (v0.2.0 and before) lock flight keys in the pooled
    /// `<db>.scope-NN.lock` files instead, so an older and a newer binary may
    /// both fetch the same key at once: one extra request, nothing worse.
    pub fn lock_flight(&self, key: &str, max_wait: Duration) -> Result<Option<ScopeLock>> {
        let Some(db) = &self.path else {
            return Ok(Some(ScopeLock::unlocked()));
        };
        let file = open_lock(&sibling(
            db,
            &format!(".flight-{:02}.lock", scope_slot(key)),
        ))?;
        let start = Instant::now();
        loop {
            if try_lock(&file, false)? {
                let mut lock = ScopeLock::unlocked();
                lock.own = Some(file);
                return Ok(Some(lock));
            }
            if !wait_more(start, max_wait) {
                return Ok(None);
            }
        }
    }
}

impl ScopeLock {
    fn unlocked() -> Self {
        Self {
            own: None,
            legacy: None,
            watch: None,
        }
    }
}

/// Number of pooled lock files: the `<db>.scope-NN.lock` older binaries use
/// (with their markers), and the `<db>.flight-NN.lock` of single-flight keys.
pub const SCOPE_LOCK_SLOTS: u64 = 64;

/// The pool slot of `scope`: FNV-1a (stable across processes, keeps URLs
/// out of file names) modulo [`SCOPE_LOCK_SLOTS`].
pub fn scope_slot(scope: &str) -> u64 {
    fnv1a(scope.as_bytes()) % SCOPE_LOCK_SLOTS
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

/// How often a contended lock is retried.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Sleeps until the next poll; `false` once `max_wait` has passed.
fn wait_more(start: Instant, max_wait: Duration) -> bool {
    let elapsed = start.elapsed();
    if elapsed >= max_wait {
        return false;
    }
    thread::sleep(LOCK_POLL.min(max_wait - elapsed));
    true
}

/// `<db><suffix>`.
fn sibling(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open scope lock {}", path.display()))
}

/// Takes `file`'s lock (shared or exclusive) if free; `Ok(false)` if another
/// handle holds it.
fn try_lock(file: &File, shared: bool) -> Result<bool> {
    let taken = if shared {
        FileExt::try_lock_shared(file)
    } else {
        FileExt::try_lock_exclusive(file)
    };
    match taken {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(false)
        }
        Err(error) => Err(error).context("acquire scope lock"),
    }
}

fn unlock(file: &File) -> Result<()> {
    FileExt::unlock(file).context("release scope lock")
}

/// The pooled file at `path` and its marker, if the file is free. Probes hold
/// the marker shared for an instant, so taking it may take a few tries.
fn take_legacy(path: &Path, marker: &Path) -> Result<Option<Legacy>> {
    let (file, marker) = (open_lock(path)?, open_lock(marker)?);
    if !try_lock(&file, false)? {
        return Ok(None);
    }
    let start = Instant::now();
    loop {
        match try_lock(&marker, false) {
            Ok(true) => return Ok(Some(Legacy { file, marker })),
            Ok(false) if start.elapsed() < LOCK_POLL => thread::sleep(Duration::from_millis(1)),
            // Never keep the pooled file without its marker.
            result => {
                unlock(&file)?;
                return result.map(|_| None);
            }
        }
    }
}

/// A thread that takes the pooled file and marker once free; dropping the
/// sender stops it. On an I/O error it retries at the next poll; `None` if
/// no thread could be started.
type Watch = (mpsc::Sender<()>, thread::JoinHandle<Option<Legacy>>);

fn watch_legacy(path: PathBuf, marker: PathBuf) -> Option<Watch> {
    let (stop, stopped) = mpsc::channel::<()>();
    let thread = thread::Builder::new().spawn(move || loop {
        if let Ok(Some(legacy)) = take_legacy(&path, &marker) {
            return Some(legacy);
        }
        if !matches!(
            stopped.recv_timeout(LOCK_POLL),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            return None;
        }
    });
    Some((stop, thread.ok()?))
}

/// Unix seconds → UTC.
#[allow(dead_code)] // used by the domain files in later steps
pub(crate) fn from_unix(seconds: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(seconds, 0)
        .ok_or_else(|| anyhow::anyhow!("invalid timestamp {seconds}"))
}
