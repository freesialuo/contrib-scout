//! The shared state: one SQLite file every agent on the machine opens, with
//! one table of marks: what agents said about a repository or an issue.
//!
//! A file made by 0.3 to 0.6 is used as it is. Its marks table is read and
//! written by column name, its cache tables and its `user_version` are left
//! alone, so those versions can go on using it.

use crate::model::{Repo, Status, Target};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::Serialize;
use std::path::Path;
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

pub struct Store {
    conn: Connection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Mark {
    pub target: String,
    pub status: Status,
    pub note: String,
    pub tags: Vec<String>,
    pub agent: String,
    pub marked_at: DateTime<Utc>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut conn =
            Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(30))?;
        let has_table = |conn: &Connection, name: &str| -> rusqlite::Result<bool> {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [name],
                |row| row.get(0),
            )
        };
        // Checked before anything is written, so an old file stays as it was.
        if has_table(&conn, OLD_LAYOUT_TABLE)? {
            bail!(
                "{} is a contrib-scout 0.2 (or older) database, which this version does not read: point --db / CONTRIB_SCOUT_DB at a new file",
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
        if !has_table(&conn, "marks")? {
            // A new file. Processes that start together all come here: the
            // write lock lets one create the table, the others find it, and
            // leave the version alone in case that one was an older version.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !has_table(&tx, "marks")? {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Writes the mark on every target in one transaction, over whatever
    /// mark is there, and returns the marks it replaced.
    pub fn set_marks(
        &mut self,
        targets: &[Target],
        status: Status,
        note: &str,
        tags: &[String],
        agent: &str,
    ) -> Result<Vec<Mark>> {
        let now = Utc::now().timestamp();
        let tags = serde_json::to_string(tags)?;
        // The write lock is taken first, so a busy file is waited for
        // instead of failing halfway.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut replaced = Vec::new();
        for target in targets {
            replaced.extend(mark_in(&tx, target)?);
            let (repo, number) = columns(target);
            // REPLACE writes a new row. In a file 0.6 also uses, that clears
            // its `seen_at` column: 0.6 would date this mark by the copy the
            // earlier marker read.
            tx.execute(
                &format!(
                    "INSERT OR REPLACE INTO marks ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                ),
                params![repo, number, status.as_str(), note, tags, agent, now],
            )?;
        }
        tx.commit()?;
        Ok(replaced)
    }

    /// Removes the marks on `targets` and returns them.
    pub fn unmark(&mut self, targets: &[Target]) -> Result<Vec<Mark>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = Vec::new();
        for target in targets {
            removed.extend(mark_in(&tx, target)?);
            let (repo, number) = columns(target);
            tx.execute(
                "DELETE FROM marks WHERE repo = ?1 AND number = ?2",
                params![repo, number],
            )?;
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn mark(&self, target: &Target) -> Result<Option<Mark>> {
        mark_in(&self.conn, target)
    }

    /// Every mark, optionally limited to one repository (its own mark and
    /// its issues'), newest first.
    pub fn marks(&self, repo: Option<&Repo>) -> Result<Vec<Mark>> {
        match repo {
            Some(repo) => query_marks(
                &self.conn,
                &format!(
                    "SELECT {COLUMNS} FROM marks WHERE repo = ?1 ORDER BY marked_at DESC, number"
                ),
                params![repo.key()],
            ),
            None => query_marks(
                &self.conn,
                &format!("SELECT {COLUMNS} FROM marks ORDER BY marked_at DESC, repo, number"),
                params![],
            ),
        }
    }
}

fn mark_in(conn: &Connection, target: &Target) -> Result<Option<Mark>> {
    let (repo, number) = columns(target);
    Ok(query_marks(
        conn,
        &format!("SELECT {COLUMNS} FROM marks WHERE repo = ?1 AND number = ?2"),
        params![repo, number],
    )?
    .pop())
}

fn query_marks(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Mark>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(args, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get(3)?,
            row.get::<_, String>(4)?,
            row.get(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    let mut marks = Vec::new();
    for row in rows {
        let (repo, number, status, note, tags, agent, at) = row?;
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
            marked_at: Utc.timestamp_opt(at, 0).single().unwrap_or_default(),
        });
    }
    Ok(marks)
}

fn columns(target: &Target) -> (String, i64) {
    match target {
        Target::Repo(repo) => (repo.key(), 0),
        Target::Issue(repo, number) => (repo.key(), i64::try_from(*number).unwrap_or(i64::MAX)),
    }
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
    use std::path::PathBuf;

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
    fn the_last_mark_wins_and_says_what_it_replaced() {
        let mut store = temp_store("marks");
        let repo: Target = "A/B".parse().unwrap();
        let issue: Target = "a/b#7".parse().unwrap();
        let both = [repo.clone(), issue.clone()];
        let first = store
            .set_marks(&both, Status::Wip, "", &["ai:banned".into()], "x")
            .unwrap();
        assert!(first.is_empty());
        let mark = store.mark(&repo).unwrap().unwrap();
        assert_eq!(
            (mark.target.as_str(), mark.status, mark.agent.as_str()),
            ("a/b", Status::Wip, "x")
        );
        assert_eq!(mark.tags, ["ai:banned"]);
        // Anyone writes over any mark, a `wip` and their own included.
        for (agent, status) in [("y", Status::Skip), ("y", Status::Wip), ("z", Status::Info)] {
            let before = store.mark(&issue).unwrap().unwrap();
            let replaced = store
                .set_marks(std::slice::from_ref(&issue), status, "note", &[], agent)
                .unwrap();
            assert_eq!(replaced, [before]);
            let now = store.mark(&issue).unwrap().unwrap();
            assert_eq!((now.status, now.agent.as_str()), (status, agent));
        }
        // And removes any mark; a target without one is not an error.
        let free: Target = "a/b#8".parse().unwrap();
        let removed = store.unmark(&[issue.clone(), free]).unwrap();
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
        store
            .set_marks(&targets, Status::Shortlist, "", &[], "x")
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
    fn a_new_file_holds_only_the_marks() {
        let path = temp_path("new-file");
        let store = Store::open(&path).unwrap();
        assert_eq!(tables(&store.conn), ["marks"]);
        assert_eq!(user_version(&store.conn), SCHEMA_VERSION);
        let mode: String = store
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete", "no switch to WAL");
        drop(store);
        // Opening again changes nothing.
        assert!(Store::open(&path).is_ok());
    }

    /// A file as 0.3 to 0.6 leave it, or their layout before `seen_at`.
    fn older_file(name: &str, seen_at: bool) -> PathBuf {
        let path = temp_path(name);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, fetched_at INTEGER NOT NULL);
             CREATE TABLE marks (repo TEXT NOT NULL, number INTEGER NOT NULL, status TEXT NOT NULL,
               note TEXT NOT NULL, tags TEXT NOT NULL DEFAULT '[]', agent TEXT NOT NULL,
               marked_at INTEGER NOT NULL, PRIMARY KEY (repo, number));
             INSERT INTO cache VALUES ('issue:o/r#4', '{}', 5);
             INSERT INTO marks VALUES ('o/r', 4, 'skip', 'kept', '[\"École:x\"]', 'a', 1000);
             INSERT INTO marks VALUES ('o/r', 0, 'info', 'rules', '[]', 'a', 1000);",
        )
        .unwrap();
        if seen_at {
            conn.execute_batch(
                "ALTER TABLE marks ADD COLUMN seen_at INTEGER;
                 UPDATE marks SET seen_at = 900;
                 PRAGMA user_version = 10;",
            )
            .unwrap();
        } else {
            conn.execute_batch("PRAGMA user_version = 1;").unwrap();
        }
        path
    }

    #[test]
    fn an_older_file_is_used_as_it_is() {
        for (name, seen_at, version) in [("v06", true, 10), ("before-seen-at", false, 1)] {
            let path = older_file(name, seen_at);
            let mut store = Store::open(&path).unwrap();
            let issue: Target = "o/r#4".parse().unwrap();
            let mark = store.mark(&issue).unwrap().unwrap();
            assert_eq!((mark.note.as_str(), mark.agent.as_str()), ("kept", "a"));
            assert_eq!(mark.tags, ["école:x"], "read as tags are written now");
            assert_eq!(store.marks(None).unwrap().len(), 2);
            let replaced = store
                .set_marks(std::slice::from_ref(&issue), Status::Wip, "", &[], "b")
                .unwrap();
            assert_eq!(replaced, [mark]);
            store.unmark(&["o/r".parse().unwrap()]).unwrap();
            // Nothing but the marks changed.
            assert_eq!(user_version(&store.conn), version);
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
            if seen_at {
                // 0.6 dates a mark by `seen_at`: the new mark has none.
                let seen: Option<i64> = store
                    .conn
                    .query_row("SELECT seen_at FROM marks WHERE number = 4", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(seen, None);
            }
        }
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
