//! The shared state: one SQLite file every agent on the machine opens, with
//! one table of marks: what agents said about a repository or an issue.
//!
//! A file made by 0.3 to 0.6 is used as it is. Its marks table is read and
//! written by column name, its cache tables and its `user_version` are left
//! alone, so those versions can go on using it.

use crate::mark::{Change, Details, Expected, Location};
use crate::model::{Repo, Status, Target};
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, TransactionBehavior};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `user_version` of a file this version creates. 0.3 to 0.6 wrote 10 and
/// refuse a larger number, which is right: a new file has no tables for
/// their cache.
const SCHEMA_VERSION: i64 = 11;

/// A table both 0.1 and 0.2 databases have and this layout never will.
const OLD_LAYOUT_TABLE: &str = "policy_marks";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS marks (
    repo      TEXT NOT NULL,
    number    INTEGER NOT NULL,   -- 0: the repository itself
    status    TEXT NOT NULL,
    note      TEXT NOT NULL,
    tags      TEXT NOT NULL DEFAULT '[]',   -- JSON array of strings
    agent     TEXT NOT NULL,
    marked_at INTEGER NOT NULL,   -- unix seconds
    PRIMARY KEY (repo, number)
);
";

const COLUMNS: &str = "repo, number, status, note, tags, agent, marked_at";

/// The same columns as they are read: the time as `2026-01-02T03:04:05Z`.
const READ: &str = "repo, number, status, note, tags, agent, strftime('%Y-%m-%dT%H:%M:%SZ', marked_at, 'unixepoch')";

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

#[derive(Debug)]
pub struct MarkConflict {
    message: String,
    pub target: String,
    pub current: Option<Mark>,
}

impl std::fmt::Display for MarkConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MarkConflict {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub target: String,
    #[serde(deserialize_with = "saved_status")]
    pub status: Status,
    pub note: String,
    pub tags: Vec<String>,
    pub agent: String,
    /// UTC, as `2026-01-02T03:04:05Z`.
    pub marked_at: String,
}

// A saved status is a string. Serde's enum decoder also accepts {"wip":null}.
fn saved_status<'de, D: serde::Deserializer<'de>>(field: D) -> Result<Status, D::Error> {
    use serde::Deserialize;

    String::deserialize(field)?
        .parse()
        .map_err(serde::de::Error::custom)
}

// The CLI prints the whole error chain. rusqlite's source repeats the SQLite
// message, and a failed connection can already include the path.
fn database_error(path: &Path, operation: &str, error: rusqlite::Error) -> anyhow::Error {
    let path = path.to_string_lossy();
    let (code, message) = match error {
        rusqlite::Error::SqliteFailure(code, message) => (code, message),
        rusqlite::Error::SqlInputError { error, msg, .. } => (error, Some(msg)),
        rusqlite::Error::InvalidPath(_) => return anyhow!("{operation} {path}: invalid path"),
        other => return anyhow!("{operation} {path}: {other}"),
    };
    let number = code.extended_code.get();
    let mut detail = message
        .as_deref()
        .filter(|text| !text.is_empty() && *text != path)
        .unwrap_or_else(|| rusqlite::ffi::code_to_str(number));
    let hint = if code.code == ErrorCode::CannotOpen {
        detail = detail.strip_suffix(&format!(": {path}")).unwrap_or(detail);
        ". Check access to the file and its parent directory. If the path is unexpected, check --db or CONTRIB_SCOUT_DB."
    } else {
        ""
    };
    anyhow!("{operation} {path}: SQLite error {number}: {detail}{hint}")
}

/// Names the file in a SQLite failure that came after `open`, as `open` does.
pub fn explain(path: &Path, error: anyhow::Error) -> anyhow::Error {
    // What was added in front of it, such as the entry of a file, stays.
    let location = error.downcast_ref::<Location>().cloned();
    let mut context: Vec<String> = error
        .chain()
        .take_while(|cause| !cause.is::<rusqlite::Error>())
        .map(ToString::to_string)
        .collect();
    match error.downcast::<rusqlite::Error>() {
        Ok(error) => {
            let mut error = database_error(path, "using", error);
            if let Some(location) = location {
                // The write attaches its location directly to the SQLite error.
                context.pop();
                error = error.context(location);
            }
            for message in context.into_iter().rev() {
                error = error.context(message);
            }
            error
        }
        Err(error) => error,
    }
}

#[derive(Debug)]
pub struct Write {
    pub replaced: Vec<Mark>,
    pub written: Option<Vec<Mark>>,
}

fn has_table(conn: &Connection, path: &Path, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
    .map_err(|error| database_error(path, &format!("checking for table {name} in"), error))
}

fn has_marks(conn: &Connection, path: &Path) -> Result<bool> {
    // Checked before anything is written, so an old file stays as it was.
    if has_table(conn, path, OLD_LAYOUT_TABLE)? {
        bail!(
            "{} is a contrib-scout 0.2 (or older) database, which this version does not read: point --db / CONTRIB_SCOUT_DB at a new file",
            path.display()
        );
    }
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| database_error(path, "reading the schema version of", error))?;
    if version > SCHEMA_VERSION {
        bail!(
            "{} was written by a newer contrib-scout (schema {version}); upgrade this binary",
            path.display()
        );
    }
    has_table(conn, path, "marks")
}

// Opening the board and taking its next transaction may observe different schemas.
fn require_marks(conn: &Connection, path: &Path) -> Result<()> {
    if !has_marks(conn, path)? {
        bail!("{} no longer has a marks table", path.display());
    }
    Ok(())
}

// A missing marks table alone does not mean this is a new board.
fn check_empty(conn: &Connection, path: &Path) -> Result<()> {
    let empty: bool = conn
        .query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master)
                AND user_version = 0 AND application_id = 0
             FROM pragma_user_version, pragma_application_id",
            [],
            |row| row.get(0),
        )
        .map_err(|error| database_error(path, "checking for an empty schema in", error))?;
    if !empty {
        bail!(
            "{} is not an empty database and has no marks table; check --db or CONTRIB_SCOUT_DB",
            path.display()
        );
    }
    Ok(())
}

// REPLACE can delete a row for *each* uniqueness conflict. The only unique
// key on both current and legacy boards is the primary key (repo, number).
// A REAL column can round two adjacent issue numbers to the same key.
fn check_key(conn: &Connection, path: &Path) -> Result<()> {
    let compatible: bool = conn
        .query_row(
            "SELECT count(*) = 2 AND count(*) FILTER (
                 WHERE i.origin = 'pk' AND x.coll = 'BINARY' AND t.[notnull]
                   AND ((x.seqno = 0 AND x.name = 'repo' AND t.type = 'TEXT')
                     OR (x.seqno = 1 AND x.name = 'number' AND t.type = 'INTEGER'))
             ) = 2
             FROM pragma_index_list('marks') AS i
             JOIN pragma_index_xinfo(i.name) AS x
             LEFT JOIN pragma_table_info('marks') AS t ON t.cid = x.cid
             WHERE i.[unique] AND x.key",
            [],
            |row| row.get(0),
        )
        .map_err(|error| database_error(path, "checking the marks key in", error))?;
    if !compatible {
        bail!(
            "{} has an incompatible marks table: expected (repo TEXT, number INTEGER) as the only unique key",
            path.display()
        );
    }
    Ok(())
}

fn location(target: &Target, change: &Change) -> Location {
    Location {
        entry: change.entry,
        target: Some(target.to_string()),
    }
}

// Both a preview and a write check the guard before validating kept details.
fn previous(conn: Option<&Connection>, target: &Target, change: &Change) -> Result<Option<Mark>> {
    let context = || location(target, change);
    let expected = change.expected.as_ref();
    let strict_tags = !matches!(change.details, Details::Replace { .. }) || expected.is_some();
    let old = match conn {
        Some(conn) => read_target(conn, target, strict_tags).with_context(context)?,
        None => None,
    };
    let checked = check(target, expected, &old);
    if change.entry.is_some() {
        checked.with_context(context)?;
    } else {
        checked?;
    }
    if let (Some(conn), Some(legacy)) = (conn, change.legacy_claim_key(target)) {
        let (repo, number) = columns(&legacy);
        let present: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM marks WHERE repo = ?1 AND number = ?2)",
                params![repo, number],
                |row| row.get(0),
            )
            .with_context(context)?;
        if present {
            let error = MarkConflict {
                message: format!("cannot claim {target} as unmarked: its 0.9.0 key {legacy} has a mark; check both targets with `marks`"),
                target: target.to_string(),
                current: None,
            };
            return Err(error).with_context(context);
        }
    }
    Ok(old)
}

// Compare option names and values as SQLite sees them, without decoding the
// filename or turning escaped delimiters into separators.
fn uri_token(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut token = String::new();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            byte
        };
        token.push(char::from(byte));
    }
    Some(token)
}

// Narrow writable URI modes to the access allowed by this connection.
fn existing_uri(uri: &str, writable_mode: &str) -> Result<String> {
    let uri = uri.split('#').next().unwrap();
    let Some((file, query)) = uri.split_once('?') else {
        return Ok(uri.to_owned());
    };
    // SQLite truncates tokens at %00. A second mode after mode=memory
    // can even re-enable file creation despite SQLITE_OPEN_READ_ONLY.
    if query.contains("%00") {
        bail!("cannot use %00 in URI options when file creation is disabled");
    }
    let mut seen_mode = false;
    let mut options = Vec::new();
    for option in query.split('&') {
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        if uri_token(name).as_deref() == Some("mode") {
            if seen_mode {
                bail!("cannot use multiple URI mode options when file creation is disabled");
            }
            seen_mode = true;
            if matches!(uri_token(value).as_deref(), Some("rw" | "rwc")) {
                options.push(writable_mode);
                continue;
            }
        }
        options.push(option);
    }
    Ok(format!("{file}?{}", options.join("&")))
}

// Connection::open interprets file: URIs. Only SQLite knows their actual path.
fn is_uri(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().starts_with(b"file:")
}

/// Read even the schema in the same snapshot. A missing board is empty,
/// without creating a file or initializing a table for the preview.
pub fn preview(
    path: &Path,
    entries: &[(Target, Change)],
    agent: &str,
) -> Result<Vec<serde_json::Value>> {
    let uri = if is_uri(path) {
        let text = path.to_str().context("expected a UTF-8 database URI")?;
        Some(existing_uri(text, "mode=ro")?)
    } else {
        None
    };
    let conn = if uri.is_some()
        || path
            .try_exists()
            .with_context(|| format!("checking {}", path.display()))?
    {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        let source = uri.as_deref().map(Path::new).unwrap_or(path);
        let conn = Connection::open_with_flags(source, flags)
            .map_err(|error| database_error(path, "opening", error))?;
        conn.busy_timeout(Duration::from_secs(30))?;
        Some(conn)
    } else {
        None
    };
    let snapshot = conn
        .as_ref()
        .map(Connection::unchecked_transaction)
        .transpose()?;
    let board = match snapshot.as_deref() {
        Some(conn) if has_marks(conn, path)? => {
            check_key(conn, path)?;
            Some(conn)
        }
        Some(conn) => {
            check_empty(conn, path)?;
            None
        }
        None => None,
    };
    let mut preview = Vec::new();
    for (target, change) in entries {
        let old = previous(board, target, change)?;
        let (note, tags) = change
            .resolve(old.as_ref())
            .with_context(|| location(target, change))?;
        preview.push(serde_json::json!({
            "entry": change.entry, "target": target.to_string(), "previous": old,
            "proposed": {"status": change.status, "note": note, "tags": tags, "agent": agent}
        }));
    }
    Ok(preview)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_for_write(path, false)
    }

    // A batch requiring an existing mark cannot commit on an empty board.
    // Run it against an empty in-memory board to report the same first error.
    pub fn open_for_write(path: &Path, requires_mark: bool) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty() && !is_uri(path) && !requires_mark)
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating the parent directory for {}", path.display()))?;
        }
        let failed = |operation: &'static str| move |error| database_error(path, operation, error);
        let mut conn = if requires_mark {
            let uri = if is_uri(path) {
                let text = path.to_str().context("expected a UTF-8 database URI")?;
                Some(existing_uri(text, "mode=rw")?)
            } else {
                if !path
                    .try_exists()
                    .with_context(|| format!("checking {}", path.display()))?
                {
                    return Self::open(Path::new(":memory:"));
                }
                None
            };
            let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_CREATE;
            let source = uri.as_deref().map(Path::new).unwrap_or(path);
            Connection::open_with_flags(source, flags).map_err(failed("opening"))?
        } else {
            Connection::open(path).map_err(failed("opening"))?
        };
        conn.busy_timeout(Duration::from_secs(30))
            .map_err(failed("setting the busy timeout for"))?;
        if !has_marks(&conn, path)? {
            // A new file. Processes that start together all come here: the
            // write lock lets one create the table, the others find it, and
            // leave the version alone in case that one was an older version.
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(failed("starting initialization of"))?;
            if !has_marks(&tx, path)? {
                // Preserve SQLite's diagnostic for a name collision, but don't
                // execute the statement until we know the file is empty.
                let create = failed("creating the marks table in");
                let mut statement = tx.prepare(SCHEMA).map_err(create)?;
                check_empty(&tx, path)?;
                if requires_mark {
                    return Self::open(Path::new(":memory:"));
                }
                statement.execute([]).map_err(create)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(failed("writing the schema version to"))?;
            }
            tx.commit()
                .map_err(failed("committing initialization of"))?;
        }
        Ok(Self {
            conn,
            path: path.to_owned(),
        })
    }

    fn begin_write(&mut self) -> Result<rusqlite::Transaction<'_>> {
        // A newer writer could have upgraded the file while we waited for
        // stdin or for the lock. Check again before reading any snapshots.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_marks(&tx, &self.path)?;
        check_key(&tx, &self.path)?;
        Ok(tx)
    }

    /// Return previous marks and, on request, the committed marks in input order.
    /// If one target is not as its change expects, nothing is written.
    pub fn set_marks<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (&'a Target, &'a Change)> + Clone,
        agent: &str,
        with_written: bool,
    ) -> Result<Write> {
        // The write lock is taken first, so a busy file is waited for
        // instead of failing halfway.
        let tx = self.begin_write()?;
        // Read once: every target of one write gets the same time.
        let now: i64 = tx.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        let mut replaced = Vec::new();
        for (target, change) in entries.clone() {
            let old = previous(Some(&tx), target, change)?;
            let (note, tags) = change
                .resolve(old.as_ref())
                .with_context(|| location(target, change))?;
            let tags = serde_json::to_string(&tags)?;
            let (repo, number) = columns(target);
            // REPLACE writes a new row. In a file 0.6 also uses, that clears
            // its `seen_at` column: 0.6 would date this mark by the copy the
            // earlier marker read.
            tx.execute(
                &format!(
                    "INSERT OR REPLACE INTO marks ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                ),
                params![repo, number, change.status.as_str(), note, tags, agent, now],
            )
            .and_then(exactly_one)
            .with_context(|| location(target, change))?;
            replaced.extend(old);
        }
        // Read after all inserts, while another writer still cannot intervene.
        let written = if with_written {
            let mut marks = Vec::new();
            for (target, change) in entries {
                let mark = read_target(&tx, target, true)
                    .and_then(|row| row.context("missing mark after writing"))
                    .with_context(|| location(target, change))?;
                marks.push(mark);
            }
            Some(marks)
        } else {
            None
        };
        tx.commit()?;
        Ok(Write { replaced, written })
    }

    /// Removes the marks on `targets` and returns them. For a single target,
    /// `expected` can require the mark the caller read.
    pub fn unmark(&mut self, targets: &[Target], expected: Option<&Expected>) -> Result<Vec<Mark>> {
        self.remove(targets.iter().map(|target| (target, expected, None)))
    }

    pub fn unmark_batch(&mut self, entries: &[(Target, Expected)]) -> Result<Vec<Mark>> {
        self.remove(
            entries
                .iter()
                .enumerate()
                .map(|(i, (target, expected))| (target, Some(expected), Some(i + 1))),
        )
    }

    fn remove<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (&'a Target, Option<&'a Expected>, Option<usize>)>,
    ) -> Result<Vec<Mark>> {
        let tx = self.begin_write()?;
        let mut removed = Vec::new();
        for (target, expected, entry) in entries {
            let result = remove_target(&tx, target, expected);
            if entry.is_some() {
                removed.extend(result.with_context(|| Location {
                    entry,
                    target: Some(target.to_string()),
                })?);
            } else {
                removed.extend(result?);
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Check compatibility in the snapshot that supplies the marks. Input may
    /// have taken long enough for another process to upgrade the board.
    pub fn read_snapshot(&self) -> Result<rusqlite::Transaction<'_>> {
        let tx = self.conn.unchecked_transaction()?;
        require_marks(&tx, &self.path)?;
        Ok(tx)
    }

    pub fn mark(&self, target: &Target) -> Result<Option<Mark>> {
        read_target(&self.conn, target, false)
    }

    /// A parent by its stored key, without parsing it as user input again.
    pub fn repo_mark(&self, repo: &str) -> Result<Option<Mark>> {
        Ok(query_marks(
            &self.conn,
            &format!("SELECT {READ} FROM marks WHERE repo = ?1 AND number = 0"),
            params![repo],
        )?
        .pop())
    }

    /// Every mark, optionally limited to one repository (its own mark and
    /// its issues'), newest first.
    pub fn marks(&self, repo: Option<&Repo>) -> Result<Vec<Mark>> {
        match repo {
            Some(repo) => query_marks(
                &self.conn,
                &format!(
                    "SELECT {READ} FROM marks WHERE repo = ?1 ORDER BY marked_at DESC, number"
                ),
                params![repo.key()],
            ),
            None => query_marks(
                &self.conn,
                &format!("SELECT {READ} FROM marks ORDER BY marked_at DESC, repo, number"),
                params![],
            ),
        }
    }
}

// A trigger can skip a write with RAISE(IGNORE) without returning a SQL error.
fn exactly_one(changed: usize) -> rusqlite::Result<()> {
    match changed {
        1 => Ok(()),
        n => Err(rusqlite::Error::StatementChangedRows(n)),
    }
}

fn remove_target(
    tx: &rusqlite::Transaction<'_>,
    target: &Target,
    expected: Option<&Expected>,
) -> Result<Option<Mark>> {
    let current = read_target(tx, target, expected.is_some())?;
    check(target, expected, &current)?;
    if current.is_none() {
        return Ok(None);
    }
    let (repo, number) = columns(target);
    tx.execute(
        "DELETE FROM marks WHERE repo = ?1 AND number = ?2",
        params![repo, number],
    )
    .and_then(exactly_one)?;
    Ok(current)
}

fn check(target: &Target, expected: Option<&Expected>, current: &Option<Mark>) -> Result<()> {
    match expected {
        // Every field counts: two changes can have the same writer, status and second.
        Some(expected) if expected.mark != *current => bail!(MarkConflict {
            message: expected.conflict.clone(),
            target: target.to_string(),
            current: current.clone(),
        }),
        _ => Ok(()),
    }
}

fn read_target(conn: &Connection, target: &Target, strict_tags: bool) -> Result<Option<Mark>> {
    let (repo, number) = columns(target);
    Ok(read_marks(
        conn,
        &format!("SELECT {READ} FROM marks WHERE repo = ?1 AND number = ?2"),
        params![repo, number],
        strict_tags,
    )?
    .pop())
}

#[cfg(test)]
thread_local! {
    // Run a second connection's write between two reads, even if the first found no rows.
    pub static AFTER_MARK_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

fn query_marks(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Mark>> {
    read_marks(conn, sql, args, false)
}

fn read_marks(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
    strict_tags: bool,
) -> Result<Vec<Mark>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(args, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get(3)?,
            row.get::<_, String>(4)?,
            row.get(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut marks = Vec::new();
    for row in rows {
        let (repo, number, status, note, tags, agent, marked_at) = row?;
        marks.push(Mark {
            target: if number == 0 {
                repo
            } else {
                format!("{repo}#{number}")
            },
            status: status.parse()?,
            note,
            // A read can show [] for bad JSON. Never preserve or compare that fallback.
            tags: match serde_json::from_str(&tags) {
                Ok(tags) => tags,
                Err(error) if strict_tags => bail!("invalid tags: {error}"),
                Err(_) => Vec::new(),
            },
            agent,
            marked_at,
        });
    }
    #[cfg(test)]
    if let Some(write) = AFTER_MARK_READ.take() {
        write();
    }
    Ok(marks)
}

fn columns(target: &Target) -> (String, i64) {
    match target {
        Target::Repo(repo) => (repo.key(), 0),
        Target::Issue(repo, number) => (repo.key(), number.get()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("contrib-scout-test-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.db");
        let _ = std::fs::remove_file(&path);
        path
    }

    fn temp_store(name: &str) -> Store {
        Store::open(&temp_path(name)).unwrap()
    }

    fn user_version(conn: &Connection) -> i64 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    fn tables(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let names = statement.query_map([], |row| row.get(0)).unwrap();
        names.map(Result::unwrap).collect()
    }

    #[test]
    fn cannot_open_after_connecting_keeps_the_operation_and_hint() {
        let code = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN);
        for detail in [None, Some("unable to open database file".to_owned())] {
            let error = rusqlite::Error::SqliteFailure(code, detail);
            let error = database_error(Path::new("state.db"), "checking", error);
            let message = format!("{error:#}");
            assert!(
                message.starts_with("checking state.db: SQLite error 14:"),
                "{message}"
            );
            assert_eq!(
                message.matches("unable to open database file").count(),
                1,
                "{message}"
            );
            assert!(message.contains("Check access"), "{message}");
        }
    }

    #[test]
    fn the_last_mark_wins_and_says_what_it_replaced() {
        let mut store = temp_store("marks");
        let repo: Target = "A/B".parse().unwrap();
        let issue: Target = "a/b#7".parse().unwrap();
        let both = [repo.clone(), issue.clone()];
        let wip = Change::new(Status::Wip, "", &["ai:banned".into()]).unwrap();
        let first = store
            .set_marks(both.iter().map(|t| (t, &wip)), "x", false)
            .unwrap();
        assert!(first.replaced.is_empty());
        let mark = store.mark(&repo).unwrap().unwrap();
        assert_eq!(
            (mark.target.as_str(), mark.status, mark.agent.as_str()),
            ("a/b", Status::Wip, "x")
        );
        assert_eq!(mark.tags, ["ai:banned"]);
        // Anyone writes over any mark, a `wip` and their own included.
        for (agent, status) in [("y", Status::Skip), ("y", Status::Wip), ("z", Status::Info)] {
            let before = store.mark(&issue).unwrap().unwrap();
            let change = Change::new(status, "note", &[]).unwrap();
            let result = store.set_marks([(&issue, &change)], agent, false).unwrap();
            assert_eq!(result.replaced, [before]);
            let now = store.mark(&issue).unwrap().unwrap();
            assert_eq!((now.status, now.agent.as_str()), (status, agent));
        }
        // And removes any mark; a target without one is not an error.
        let free: Target = "a/b#8".parse().unwrap();
        let removed = store.unmark(&[issue.clone(), free], None).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(
            (removed[0].agent.as_str(), removed[0].note.as_str()),
            ("z", "note")
        );
        assert!(store.mark(&issue).unwrap().is_none());
        assert!(store.mark(&repo).unwrap().is_some());
    }

    #[test]
    fn marks_are_listed_newest_first() {
        let mut store = temp_store("order");
        let targets: Vec<Target> = ["a/b", "a/b#7", "c/d#1"]
            .iter()
            .map(|t| t.parse().unwrap())
            .collect();
        let change = Change::new(Status::Shortlist, "", &[]).unwrap();
        store
            .set_marks(targets.iter().map(|t| (t, &change)), "x", false)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE marks SET marked_at = marked_at - 10 WHERE number = 0",
                [],
            )
            .unwrap();
        let names = |marks: Vec<Mark>| marks.into_iter().map(|m| m.target).collect::<Vec<_>>();
        assert_eq!(names(store.marks(None).unwrap()), ["a/b#7", "c/d#1", "a/b"]);
        let repo = "A/B".parse().unwrap();
        assert_eq!(names(store.marks(Some(&repo)).unwrap()), ["a/b#7", "a/b"]);
    }

    #[test]
    fn search_starts_its_snapshot_after_gh_returns() {
        let store = temp_store("search-transaction");
        crate::search(&store, crate::Kind::Repos, &["q".into()], |_| {
            assert!(store.conn.is_autocommit());
            Ok(br#"[{"fullName":"o/r"}]"#.to_vec())
        })
        .unwrap();
        assert!(store.conn.is_autocommit());
    }

    #[test]
    fn annotate_refuses_an_upgrade_between_open_and_read() {
        let path = older_file("annotate-upgrade");
        let store = Store::open(&path).unwrap();
        let repo = "o/r".parse().unwrap();
        let input = r#"[{"number":4}]"#;
        assert!(crate::annotate_issues(&store, input, Some(&repo)).is_ok());

        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let fresh = Store::open(&path).err().unwrap().to_string();
        assert!(fresh.contains("newer contrib-scout"), "{fresh}");
        let pending = crate::annotate_issues(&store, input, Some(&repo)).unwrap_err();
        assert_eq!(pending.to_string(), fresh);
    }

    #[test]
    fn a_new_file_holds_only_the_marks() {
        let path = temp_path("new-file");
        let store = Store::open(&path).unwrap();
        assert_eq!(tables(&store.conn), ["marks"]);
        // v0.7.0 refuses any version above 11 and reads these columns by name.
        assert_eq!(user_version(&store.conn), 11);
        store
            .conn
            .prepare(
                "SELECT repo, number, status, note, tags, agent,
                        strftime('%Y-%m-%dT%H:%M:%SZ', marked_at, 'unixepoch')
                 FROM marks WHERE repo = ?1 AND number = ?2",
            )
            .unwrap();
        let mode: String = store
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete", "no switch to WAL");
        drop(store);
        // Opening again changes nothing.
        assert!(Store::open(&path).is_ok());
    }

    #[test]
    fn initialization_leaves_unrelated_databases_alone() {
        for (name, sql, version) in [
            ("inventory", "CREATE TABLE inventory(id INTEGER)", 0),
            ("versioned", "CREATE TABLE inventory(id INTEGER)", 3),
            ("view", "CREATE VIEW inventory AS SELECT 1", 0),
            ("version-only", "", 3),
            ("app-id", "PRAGMA application_id = 42", 0),
        ] {
            let path = temp_path(name);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            let before = std::fs::read(&path).unwrap();
            let error = Store::open(&path).err().unwrap().to_string();
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(preview(&path, &[], "a").is_err());
        }
    }

    #[test]
    fn initialization_rechecks_the_version_after_waiting_for_a_writer() {
        let path = temp_path("initial-upgrade");
        let other = Connection::open(&path).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; PRAGMA user_version = 12;")
            .unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let opened = std::thread::spawn(move || {
            let result = Store::open(&path);
            send.send(()).unwrap();
            result.err().unwrap().to_string()
        });
        assert!(receive.recv_timeout(Duration::from_millis(500)).is_err());
        other.execute_batch("COMMIT").unwrap();
        assert!(opened.join().unwrap().contains("newer contrib-scout"));
        assert_eq!(user_version(&other), 12);
        assert!(tables(&other).is_empty());
    }

    #[test]
    fn an_open_store_refuses_writes_after_a_schema_upgrade() {
        let path = older_file("upgraded");
        let mut store = Store::open(&path).unwrap();
        let target = "o/r#4".parse().unwrap();
        let old = store.mark(&target).unwrap();
        let mut change = Change::keep(Status::Wip);
        change.expected = Some(Expected {
            mark: old.clone(),
            conflict: "changed".into(),
        });
        let other = Connection::open(&path).unwrap();
        other
            .execute_batch(
                "ALTER TABLE marks ADD COLUMN handoff TEXT;
                 UPDATE marks SET handoff = 'keep';
                 PRAGMA user_version = 12;",
            )
            .unwrap();
        for error in [
            store
                .set_marks([(&target, &change)], "b", false)
                .unwrap_err(),
            store
                .unmark(std::slice::from_ref(&target), change.expected.as_ref())
                .unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("newer contrib-scout"),
                "{error:#}"
            );
        }
        assert_eq!(store.mark(&target).unwrap(), old);
        let kept: i64 = other
            .query_row(
                "SELECT count(*) FROM marks WHERE handoff = 'keep'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 2);
    }

    #[test]
    fn a_restored_table_must_still_identify_marks_by_repo_and_number() {
        for (name, sql) in [
            (
                "missing-key",
                "ALTER TABLE marks RENAME TO saved;
                 CREATE TABLE marks AS SELECT * FROM saved;",
            ),
            (
                "wrong-key",
                "ALTER TABLE marks RENAME TO saved;
                 CREATE TABLE marks AS SELECT * FROM saved;
                 CREATE UNIQUE INDEX restored_repo ON marks(repo);",
            ),
            (
                "extra-key",
                "CREATE UNIQUE INDEX restored_repo ON marks(repo);",
            ),
            (
                "expression-key",
                "CREATE UNIQUE INDEX restored_expr ON marks(lower(repo));",
            ),
        ] {
            let path = temp_path(name);
            let mut store = Store::open(&path).unwrap();
            let repo = "o/r".parse().unwrap();
            let issue = "o/r#1".parse().unwrap();
            let mut change = Change::keep(Status::Wip);
            store.set_marks([(&repo, &change)], "a", false).unwrap();
            let before = store.marks(None).unwrap();
            Connection::open(&path).unwrap().execute_batch(sql).unwrap();
            change.expected = Some(crate::mark::if_unmarked(std::slice::from_ref(&issue)).unwrap());
            assert!(store.set_marks([(&issue, &change)], "b", false).is_err());
            assert!(store.unmark(&[repo], None).is_err());
            assert_eq!(store.marks(None).unwrap(), before);
            assert!(preview(&path, &[(issue, change)], "b").is_err());
        }
    }

    #[test]
    fn a_restored_key_must_store_issue_numbers_exactly() {
        let path = temp_path("rounded-number");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&SCHEMA.replacen("INTEGER", "REAL", 1))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO marks VALUES ('o/r', 9007199254740992, 'wip', 'keep', '[]', 'a', 0);",
        )
        .unwrap();
        let mut store = Store::open(&path).unwrap();
        let target = "o/r#9007199254740993".parse().unwrap();
        let mut change = Change::keep(Status::Wip);
        change.expected = Some(crate::mark::if_unmarked(std::slice::from_ref(&target)).unwrap());
        let error = store
            .set_marks([(&target, &change)], "b", false)
            .unwrap_err();
        assert!(
            error.to_string().contains("incompatible marks table"),
            "{error:#}"
        );
        let note: String = conn
            .query_row("SELECT note FROM marks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(note, "keep");
    }

    /// A file as 0.3 to 0.6 leave it.
    fn older_file(name: &str) -> PathBuf {
        let path = temp_path(name);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, fetched_at INTEGER NOT NULL);
             CREATE TABLE marks (repo TEXT NOT NULL, number INTEGER NOT NULL, status TEXT NOT NULL,
               note TEXT NOT NULL, tags TEXT NOT NULL DEFAULT '[]', agent TEXT NOT NULL,
               marked_at INTEGER NOT NULL, seen_at INTEGER, PRIMARY KEY (repo, number));
             INSERT INTO cache VALUES ('issue:o/r#4', '{}', 5);
             INSERT INTO marks VALUES ('o/r', 4, 'skip', 'kept', '[\"ai:x\"]', 'a', 1767323045, 900);
             INSERT INTO marks VALUES ('o/r', 0, 'info', 'rules', '[]', 'a', 1000, 900);
             PRAGMA user_version = 10;",
        )
        .unwrap();
        path
    }

    #[test]
    fn an_older_file_is_used_as_it_is() {
        let path = older_file("v06");
        let mut store = Store::open(&path).unwrap();
        let issue: Target = "o/r#4".parse().unwrap();
        let mark = store.mark(&issue).unwrap().unwrap();
        assert_eq!((mark.note.as_str(), mark.agent.as_str()), ("kept", "a"));
        assert_eq!(mark.tags, ["ai:x"]);
        // The time it was given, to the second.
        assert_eq!(mark.marked_at, "2026-01-02T03:04:05Z");
        assert_eq!(store.marks(None).unwrap().len(), 2);
        let change = Change::new(Status::Wip, "", &[]).unwrap();
        let result = store.set_marks([(&issue, &change)], "b", false).unwrap();
        assert_eq!(result.replaced, [mark]);
        store.unmark(&["o/r".parse().unwrap()], None).unwrap();
        // Nothing but the marks changed.
        assert_eq!(user_version(&store.conn), 10);
        assert_eq!(tables(&store.conn), ["cache", "marks"]);
        let cached: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM cache", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cached, 1);
        let mode: String = store
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal", "the file keeps its mode");
        // 0.6 dates a mark by `seen_at`: the new mark has none.
        let seen: Option<i64> = store
            .conn
            .query_row("SELECT seen_at FROM marks WHERE number = 4", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(seen, None);
    }

    #[test]
    fn keeping_details_preserves_distinct_tags_from_older_files() {
        let mut store = Store::open(&older_file("keep-old")).unwrap();
        let issue: Target = "o/r#4".parse().unwrap();
        // 0.4 lowercased ASCII only. Both tags could occur on the same mark.
        store
            .conn
            .execute(
                "UPDATE marks SET tags = ?1 WHERE number = 4",
                [r#"["École:x","école:x"]"#],
            )
            .unwrap();
        let before = store.mark(&issue).unwrap().unwrap();
        let keep = Change::keep(Status::Info);
        let result = store.set_marks([(&issue, &keep)], "worker", false).unwrap();
        assert_eq!(result.replaced, std::slice::from_ref(&before));
        let after = store.mark(&issue).unwrap().unwrap();
        assert_eq!(after.tags, ["École:x", "école:x"]);
        assert_eq!(after.note, before.note);
        assert_eq!(after.status, Status::Info);
        assert_eq!(user_version(&store.conn), 10);
    }

    #[test]
    fn keeping_details_never_replaces_unreadable_tags_with_an_empty_list() {
        let mut store = Store::open(&older_file("invalid-tags")).unwrap();
        let issue: Target = "o/r#4".parse().unwrap();
        let keep = Change::keep(Status::Wip);
        let edit = Change::edit_tags(Status::Wip, &["new".into()], &[]).unwrap();
        for tags in [r#"["bad tag"]"#, "broken JSON"] {
            store
                .conn
                .execute("UPDATE marks SET tags = ?1 WHERE number = 4", [tags])
                .unwrap();
            for change in [&keep, &edit] {
                let error = store
                    .set_marks([(&issue, change)], "worker", false)
                    .unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains("o/r#4") && message.contains("tag"),
                    "{message}"
                );
            }
            let row: (String, String) = store
                .conn
                .query_row(
                    "SELECT status, tags FROM marks WHERE number = 4",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(row, ("skip".into(), tags.into()));
        }
        // Ordinary reads and replacements still tolerate the malformed tag list.
        assert!(store.mark(&issue).unwrap().unwrap().tags.is_empty());
        let replace = Change::new(Status::Wip, "", &[]).unwrap();
        assert!(store
            .set_marks([(&issue, &replace)], "worker", false)
            .is_ok());
    }

    #[test]
    fn written_includes_changes_from_the_last_insert() {
        let mut store = temp_store("written-trigger");
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER late_change AFTER INSERT ON marks WHEN NEW.number = 2
                 BEGIN UPDATE marks SET note = 'changed' WHERE number = 1; END;",
            )
            .unwrap();
        let first = "o/r#1".parse().unwrap();
        let second = "o/r#2".parse().unwrap();
        let change = Change::new(Status::Wip, "", &[]).unwrap();
        let result = store
            .set_marks([(&first, &change), (&second, &change)], "a", true)
            .unwrap();
        let written = result.written.unwrap();
        assert_eq!(written[0].note, "changed");
        assert_eq!(written, store.marks(None).unwrap());
    }

    #[test]
    fn a_failed_commit_returns_no_snapshots() {
        let mut store = temp_store("written-commit");
        store
            .conn
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE child (id INTEGER REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER fail_commit AFTER INSERT ON marks
                 BEGIN INSERT INTO child VALUES (1); END;",
            )
            .unwrap();
        let target = "o/r".parse().unwrap();
        let change = Change::new(Status::Wip, "", &[]).unwrap();
        let error = store
            .set_marks([(&target, &change)], "a", true)
            .unwrap_err();
        assert!(error.to_string().contains("FOREIGN KEY"), "{error:#}");
        assert!(store.mark(&target).unwrap().is_none());
    }

    #[test]
    fn a_mark_is_dated_now_in_seconds() {
        let mut store = temp_store("now");
        let targets: Vec<Target> = ["a/b", "a/b#7"]
            .iter()
            .map(|t| t.parse().unwrap())
            .collect();
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let change = Change::new(Status::Wip, "", &[]).unwrap();
        store
            .set_marks(targets.iter().map(|t| (t, &change)), "x", false)
            .unwrap();
        let mut statement = store.conn.prepare("SELECT marked_at FROM marks").unwrap();
        let written: Vec<i64> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(written.len(), 2);
        assert_eq!(written[0], written[1], "one write, one time");
        // SQLite reads a coarser clock, which can be a tick behind.
        assert!(
            (before - 1..=before + 5).contains(&written[0]),
            "{written:?}"
        );
        // And read back as that second.
        let read: i64 = store
            .conn
            .query_row(
                "SELECT unixepoch(?1)",
                [store.mark(&targets[0]).unwrap().unwrap().marked_at],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(read, written[0]);
    }

    #[test]
    fn opening_a_new_file_waits_for_whoever_is_creating_it() {
        let path = temp_path("create-wait");
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let opened = std::thread::spawn(move || {
            let store = Store::open(&path).map(|store| tables(&store.conn));
            let _ = send.send(());
            store.map_err(|error| error.to_string())
        });
        // It neither fails nor goes ahead while the file is being written.
        assert!(receive.recv_timeout(Duration::from_millis(500)).is_err());
        other.execute_batch("COMMIT").unwrap();
        assert_eq!(opened.join().unwrap().unwrap(), ["marks"]);
    }

    #[test]
    fn other_layouts_are_refused_and_left_alone() {
        for (name, version) in [("v01", 1), ("v02", 3)] {
            let path = temp_path(name);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE policy_marks (repo TEXT); CREATE TABLE meta (k TEXT);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            let error = Store::open(&path).err().unwrap().to_string();
            assert!(
                error.contains("is a contrib-scout 0.2 (or older) database"),
                "{error}"
            );
            assert_eq!(tables(&conn), ["meta", "policy_marks"]);
        }
        let path = temp_path("newer");
        let store = Store::open(&path).unwrap();
        store
            .conn
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(store);
        let error = Store::open(&path).err().unwrap().to_string();
        assert!(error.contains("newer contrib-scout"), "{error}");
    }

    #[test]
    fn opening_an_existing_file_takes_no_write_lock() {
        let path = temp_path("readers");
        drop(Store::open(&path).unwrap());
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
}
