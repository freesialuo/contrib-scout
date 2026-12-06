//! `repo_marks` (schema V4): one `skip` or `good` mark per repository.
//!
//! Columns: `repo` `owner/name` (`COLLATE NOCASE`), `verdict` `skip` | `good`,
//! `note`, `marked_by`, `marked_at` (Unix seconds). No history table.

use super::{from_unix, Store};
use crate::error::Result;
use crate::models::RepoName;
use crate::repo_marks::{RepoMark, RepoVerdict};
use anyhow::{anyhow, Context};
use rusqlite::{params, OptionalExtension, Row, TransactionBehavior};
use std::collections::HashMap;

const COLUMNS: &str = "repo, verdict, note, marked_by, marked_at";

struct RawMark {
    repo: String,
    verdict: String,
    note: String,
    marked_by: String,
    marked_at: i64,
}

fn raw_mark(row: &Row<'_>) -> rusqlite::Result<RawMark> {
    Ok(RawMark {
        repo: row.get(0)?,
        verdict: row.get(1)?,
        note: row.get(2)?,
        marked_by: row.get(3)?,
        marked_at: row.get(4)?,
    })
}

impl RawMark {
    fn into_mark(self) -> Result<RepoMark> {
        let repo = self.repo.clone();
        let context = |what: &str| format!("stored repository mark {repo} {what}");
        Ok(RepoMark {
            repo: self.repo.parse().with_context(|| context("repo"))?,
            verdict: match self.verdict.as_str() {
                "skip" => RepoVerdict::Skip,
                "good" => RepoVerdict::Good,
                other => return Err(anyhow!("{}: unknown verdict {other:?}", context("verdict"))),
            },
            note: self.note,
            marked_by: self
                .marked_by
                .parse()
                .with_context(|| context("marked_by"))?,
            marked_at: from_unix(self.marked_at)?,
        })
    }
}

impl Store {
    /// The mark stored for `repo`, if any.
    pub fn repo_mark(&self, repo: &RepoName) -> Result<Option<RepoMark>> {
        let sql = format!("SELECT {COLUMNS} FROM repo_marks WHERE repo = ?1");
        self.conn
            .query_row(&sql, params![repo.to_string()], raw_mark)
            .optional()?
            .map(RawMark::into_mark)
            .transpose()
    }

    /// Inserts or replaces the repository's mark. Returns the mark it
    /// replaced. Callers validate first ([`RepoMark::new`]).
    pub fn put_repo_mark(&mut self, mark: &RepoMark) -> Result<Option<RepoMark>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = format!("SELECT {COLUMNS} FROM repo_marks WHERE repo = ?1");
        let previous = tx
            .query_row(&sql, params![mark.repo.to_string()], raw_mark)
            .optional()?
            .map(RawMark::into_mark)
            .transpose()?;
        tx.execute(
            "INSERT OR REPLACE INTO repo_marks (repo, verdict, note, marked_by, marked_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                mark.repo.to_string(),
                mark.verdict.as_str(),
                mark.note,
                mark.marked_by.as_str(),
                mark.marked_at.timestamp(),
            ],
        )?;
        tx.commit()?;
        Ok(previous)
    }

    /// Deletes the repository's mark. Returns the removed one.
    pub fn delete_repo_mark(&mut self, repo: &RepoName) -> Result<Option<RepoMark>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sql = format!("SELECT {COLUMNS} FROM repo_marks WHERE repo = ?1");
        let existing = tx
            .query_row(&sql, params![repo.to_string()], raw_mark)
            .optional()?
            .map(RawMark::into_mark)
            .transpose()?;
        if existing.is_some() {
            tx.execute(
                "DELETE FROM repo_marks WHERE repo = ?1",
                params![repo.to_string()],
            )?;
            tx.commit()?;
        }
        Ok(existing)
    }

    /// Repository marks (only `verdict`, when given), newest first. A row
    /// this version cannot read (say, a verdict written by a newer version)
    /// is left out; one message per such row comes back with the marks.
    pub fn repo_marks(&self, verdict: Option<RepoVerdict>) -> Result<(Vec<RepoMark>, Vec<String>)> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM repo_marks
             WHERE ?1 IS NULL OR verdict = ?1
             ORDER BY marked_at DESC, repo"
        ))?;
        let raws = stmt
            .query_map(params![verdict.map(RepoVerdict::as_str)], raw_mark)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut marks = Vec::new();
        let mut skipped = Vec::new();
        for raw in raws {
            match raw.into_mark() {
                Ok(mark) => marks.push(mark),
                Err(error) => skipped.push(format!("{error:#}")),
            }
        }
        Ok((marks, skipped))
    }

    /// Every readable repository mark by [`RepoName::key`], for the filters
    /// in `discover`, `candidates` and `issue inbox`; plus one message per
    /// unreadable row, as [`Store::repo_marks`].
    pub fn repo_marks_by_key(&self) -> Result<(HashMap<String, RepoMark>, Vec<String>)> {
        let (marks, skipped) = self.repo_marks(None)?;
        let by_key = marks
            .into_iter()
            .map(|mark| (mark.repo.key(), mark))
            .collect();
        Ok((by_key, skipped))
    }
}
