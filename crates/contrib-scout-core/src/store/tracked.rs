//! `tracked_repos`: the scope refreshed by `sync --all-tracked` (§9). Step 5 owns this file.
//!
//! These supersede the `track` / `untrack` / `tracked` stubs in `repos.rs`
//! (different names so both files compile side by side).

use super::{from_unix, Store};
use crate::error::Result;
use crate::models::{AgentId, RepoName};
use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedRepo {
    pub repo: RepoName,
    #[serde(default)]
    pub added_by: Option<AgentId>,
    pub added_at: DateTime<Utc>,
}

/// A tracked repository with its local sync health (`track list`, `doctor`).
/// Serialized flat: the [`TrackedRepo`] fields plus the sync fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedStatus {
    #[serde(flatten)]
    pub tracked: TrackedRepo,
    /// When the last sync pass (complete or not) started; `None` when never synced.
    pub last_sync_at: Option<DateTime<Utc>>,
    /// The last pass stopped early; `None` when never synced.
    pub partial: Option<bool>,
    /// Open issues (not PRs) in the local index; `None` when never synced.
    pub open_issues: Option<u64>,
    /// A `Default`-mode sync would send requests: never synced, partial, or
    /// the last pass is at least `issue_index_ttl` old ([`sync_is_stale`]).
    pub stale: bool,
}

impl TrackedStatus {
    /// No sync of this repository has stored any state yet.
    pub fn never_synced(&self) -> bool {
        self.partial.is_none()
    }
}

/// Whether a `Default`-mode sync would refresh the index: the same rule the
/// indexer uses to skip a repository as `fresh` (complete pass younger than `ttl`).
pub fn sync_is_stale(
    last_sync_at: Option<DateTime<Utc>>,
    partial: bool,
    now: DateTime<Utc>,
    ttl: Duration,
) -> bool {
    let within_ttl =
        !partial && last_sync_at.is_some_and(|at| (now - at).to_std().is_ok_and(|age| age < ttl));
    !within_ttl
}

impl Store {
    /// Adds to the scheduled-sync set; returns false if already tracked.
    pub fn add_tracked(
        &mut self,
        repo: &RepoName,
        by: Option<&AgentId>,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        let inserted = self.conn.execute(
            "INSERT INTO tracked_repos (repo, added_by, added_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(repo) DO NOTHING",
            params![repo.to_string(), by.map(AgentId::as_str), at.timestamp()],
        )?;
        Ok(inserted > 0)
    }

    /// Returns false if it was not tracked.
    pub fn remove_tracked(&mut self, repo: &RepoName) -> Result<bool> {
        let removed = self.conn.execute(
            "DELETE FROM tracked_repos WHERE repo = ?1",
            params![repo.to_string()],
        )?;
        Ok(removed > 0)
    }

    /// Every tracked repository, by name.
    pub fn tracked_repos(&self) -> Result<Vec<TrackedRepo>> {
        let mut stmt = self.conn.prepare(
            "SELECT repo, added_by, added_at FROM tracked_repos ORDER BY repo COLLATE NOCASE",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, by, at)| {
                Ok(TrackedRepo {
                    repo: repo
                        .parse()
                        .with_context(|| format!("stored tracked repo {repo:?}"))?,
                    added_by: by
                        .map(|by| by.parse())
                        .transpose()
                        .with_context(|| format!("stored tracked repo {repo:?} added_by"))?,
                    added_at: from_unix(at)?,
                })
            })
            .collect()
    }

    /// Every tracked repository with its sync state and open-issue count, by
    /// name. `ttl` is the configured `issue_index_ttl`. Local only.
    pub fn tracked_status(&self, now: DateTime<Utc>, ttl: Duration) -> Result<Vec<TrackedStatus>> {
        let tracked = self.tracked_repos()?;
        let mut synced = self.conn.prepare(
            "SELECT EXISTS (SELECT 1 FROM sync_state WHERE repo = ?1),
                    (SELECT COUNT(*) FROM issues
                      WHERE repo = ?1 AND state = 'open'
                        AND (CASE WHEN json_valid(raw_json)
                                  THEN json_type(raw_json, '$.pull_request') END) IS NULL)",
        )?;
        let mut status = Vec::with_capacity(tracked.len());
        for entry in tracked {
            let (has_state, open): (bool, i64) = synced
                .query_row(params![entry.repo.to_string()], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            let (last_sync_at, partial, open_issues) = if has_state {
                let state = self.sync_state(&entry.repo)?;
                (
                    state.last_sync_at,
                    Some(state.partial),
                    Some(u64::try_from(open).unwrap_or_default()),
                )
            } else {
                (None, None, None)
            };
            status.push(TrackedStatus {
                stale: sync_is_stale(last_sync_at, partial.unwrap_or(false), now, ttl),
                tracked: entry,
                last_sync_at,
                partial,
                open_issues,
            });
        }
        Ok(status)
    }
}
