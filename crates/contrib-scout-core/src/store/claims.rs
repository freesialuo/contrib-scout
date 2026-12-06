//! `claims`, `gate_log` (§6, §8, §9). Step 6 owns this file.
//!
//! A claim is *live* while its status is `active` or `submitted` (see
//! [`ClaimStatus::is_live`]) and its lease has not lapsed. The partial unique index
//! `claims_one_active` (widened to both live statuses by schema V2) guarantees
//! at most one live claim per issue across processes; writes run in an
//! IMMEDIATE transaction that first expires stale leases.

use super::{from_unix, Store};
use crate::error::Result;
use crate::models::{
    AgentId, Claim, ClaimOutcome, ClaimRecord, ClaimStatus, GateFinding, GateLogEntry, GateReport,
    IssueRef,
};
use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension, Row, Transaction, TransactionBehavior};

/// SQL list of the statuses that hold an issue (subject to the lease). Keep in
/// sync with [`ClaimStatus::is_live`], schema V2's `claims_one_active`, and
/// the claims rule in `cache.rs`'s prune list.
const LIVE: &str = "('active', 'submitted')";

const CLAIM_COLUMNS: &str = "issue_ref, agent_id, claimed_at, lease_until, status, branch, pr_url";

fn claim_from_row(row: &Row<'_>) -> rusqlite::Result<ClaimRow> {
    Ok(ClaimRow {
        issue: row.get(0)?,
        agent: row.get(1)?,
        claimed_at: row.get(2)?,
        lease_until: row.get(3)?,
        status: row.get(4)?,
        branch: row.get(5)?,
        pr_url: row.get(6)?,
    })
}

/// Raw columns; converted outside rusqlite so parse errors keep their context.
struct ClaimRow {
    issue: String,
    agent: String,
    claimed_at: i64,
    lease_until: i64,
    status: String,
    branch: Option<String>,
    pr_url: Option<String>,
}

impl ClaimRow {
    fn into_claim(self) -> Result<Claim> {
        Ok(Claim {
            issue: self
                .issue
                .parse()
                .with_context(|| format!("stored claim issue {:?}", self.issue))?,
            agent: self
                .agent
                .parse()
                .with_context(|| format!("stored claim agent {:?}", self.agent))?,
            claimed_at: from_unix(self.claimed_at)?,
            lease_until: from_unix(self.lease_until)?,
            status: ClaimStatus::from_stored(&self.status),
            branch: self.branch,
            pr_url: self.pr_url,
        })
    }
}

/// What [`Store::recover_submitted_claim`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// The lapsed submission was restored: a new `submitted` claim with its `pr_url`.
    Recovered { claim: Claim },
    /// A live claim exists (another agent's, or the caller's own taken in
    /// the meantime); it was left unchanged and nothing was written.
    Held { claim: Claim },
    /// The lapsed submission is no longer the most recent claim on the issue
    /// (or no longer matches); nothing was written.
    Superseded,
}

/// Marks live claims whose lease lapsed (`lease_until <= now`) as expired.
fn expire_stale(tx: &Transaction<'_>, now_s: i64) -> Result<usize> {
    Ok(tx.execute(
        &format!(
            "UPDATE claims SET status = 'expired', updated_at = ?1
             WHERE status IN {LIVE} AND lease_until <= ?1"
        ),
        params![now_s],
    )?)
}

impl Store {
    /// Expires stale leases, then acquires, renews, or reports the holder.
    ///
    /// A lease is stale once `lease_until <= now`. Renewal sets the lease to
    /// `lease_until` and keeps the original `claimed_at`, the status (a
    /// `submitted` claim stays submitted) and the PR; `branch` replaces the
    /// stored one only when given.
    pub fn claim_issue(
        &mut self,
        issue: &IssueRef,
        agent: &AgentId,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
        branch: Option<&str>,
    ) -> Result<ClaimOutcome> {
        let issue_ref = issue.to_string();
        let now_s = now.timestamp();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_stale(&tx, now_s)?;
        let current = tx
            .query_row(
                &format!(
                    "SELECT {CLAIM_COLUMNS}, id FROM claims WHERE issue_ref = ?1 AND status IN {LIVE}"
                ),
                params![issue_ref],
                |row| Ok((claim_from_row(row)?, row.get::<_, i64>(7)?)),
            )
            .optional()?;
        let outcome = match current {
            Some((row, id)) if row.agent == agent.as_str() => {
                tx.execute(
                    "UPDATE claims SET lease_until = ?2, branch = COALESCE(?3, branch), updated_at = ?4
                     WHERE id = ?1",
                    params![id, lease_until.timestamp(), branch, now_s],
                )?;
                let mut claim = row.into_claim()?;
                claim.lease_until = from_unix(lease_until.timestamp())?;
                if let Some(branch) = branch {
                    claim.branch = Some(branch.to_owned());
                }
                ClaimOutcome::Renewed { claim }
            }
            Some((row, _)) => ClaimOutcome::HeldByOther {
                claim: row.into_claim()?,
            },
            None => {
                tx.execute(
                    "INSERT INTO claims (issue_ref, agent_id, claimed_at, lease_until, status, branch, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?3)",
                    params![
                        issue_ref,
                        agent.as_str(),
                        now_s,
                        lease_until.timestamp(),
                        branch
                    ],
                )?;
                ClaimOutcome::Acquired {
                    claim: Claim {
                        issue: issue.clone(),
                        agent: agent.clone(),
                        claimed_at: from_unix(now_s)?,
                        lease_until: from_unix(lease_until.timestamp())?,
                        status: ClaimStatus::Active,
                        branch: branch.map(str::to_owned),
                        pr_url: None,
                    },
                }
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// `claim submit`: marks `agent`'s live claim on `issue` as `submitted`,
    /// records `pr_url`, and sets the lease to `lease_until`. Returns `None`
    /// when `agent` holds no live claim (an already lapsed lease counts as not
    /// held; it is marked expired). Submitting again replaces the PR URL.
    pub fn submit_claim(
        &mut self,
        issue: &IssueRef,
        agent: &AgentId,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
        pr_url: &str,
    ) -> Result<Option<Claim>> {
        let now_s = now.timestamp();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_stale(&tx, now_s)?;
        let changed = tx.execute(
            &format!(
                "UPDATE claims SET status = 'submitted', pr_url = ?3, lease_until = ?4, updated_at = ?5
                 WHERE issue_ref = ?1 AND agent_id = ?2 AND status IN {LIVE}"
            ),
            params![
                issue.to_string(),
                agent.as_str(),
                pr_url,
                lease_until.timestamp(),
                now_s
            ],
        )?;
        let claim = if changed == 0 {
            None
        } else {
            Some(
                tx.query_row(
                    &format!(
                        "SELECT {CLAIM_COLUMNS} FROM claims
                         WHERE issue_ref = ?1 AND agent_id = ?2 AND status = 'submitted'"
                    ),
                    params![issue.to_string(), agent.as_str()],
                    claim_from_row,
                )?
                .into_claim()?,
            )
        };
        tx.commit()?;
        Ok(claim)
    }

    /// `gate start` claim recovery, in one IMMEDIATE transaction (so a
    /// failure never leaves an `active` claim without its PR).
    ///
    /// After expiring stale leases it re-validates, inside the transaction,
    /// what the gate decided from: there is no live claim on `issue`, and the
    /// most recent claim row is still `expected` (the lapsed submission read
    /// by the gate: same agent, which must be `agent`, same `claimed_at`,
    /// `lease_until` and `pr_url`) and is `expired`. Only then does it insert
    /// a new `submitted` claim for `agent` with that `pr_url` and the lease
    /// set to `lease_until`. Otherwise nothing is written: a live claim
    /// (whoever holds it, the caller included, whose `pr_url` and lease are
    /// left as they are) is [`Recovery::Held`], anything else
    /// [`Recovery::Superseded`].
    pub fn recover_submitted_claim(
        &mut self,
        issue: &IssueRef,
        agent: &AgentId,
        expected: &Claim,
        now: DateTime<Utc>,
        lease_until: DateTime<Utc>,
    ) -> Result<Recovery> {
        let issue_ref = issue.to_string();
        let now_s = now.timestamp();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_stale(&tx, now_s)?;
        let live = tx
            .query_row(
                &format!(
                    "SELECT {CLAIM_COLUMNS} FROM claims WHERE issue_ref = ?1 AND status IN {LIVE}"
                ),
                params![issue_ref],
                claim_from_row,
            )
            .optional()?;
        if let Some(row) = live {
            let claim = row.into_claim()?;
            tx.commit()?;
            return Ok(Recovery::Held { claim });
        }
        let latest = tx
            .query_row(
                &format!(
                    "SELECT {CLAIM_COLUMNS} FROM claims WHERE issue_ref = ?1 ORDER BY id DESC LIMIT 1"
                ),
                params![issue_ref],
                claim_from_row,
            )
            .optional()?
            .map(ClaimRow::into_claim)
            .transpose()?;
        let still_expected = latest.as_ref().is_some_and(|latest| {
            latest.status == ClaimStatus::Expired
                && &latest.agent == agent
                && latest.agent == expected.agent
                && latest.claimed_at == expected.claimed_at
                && latest.lease_until == expected.lease_until
                && latest.pr_url.is_some()
                && latest.pr_url == expected.pr_url
        });
        let (Some(pr_url), true) = (expected.pr_url.as_deref(), still_expected) else {
            tx.commit()?;
            return Ok(Recovery::Superseded);
        };
        tx.execute(
            "INSERT INTO claims (issue_ref, agent_id, claimed_at, lease_until, status, pr_url, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'submitted', ?5, ?3)",
            params![
                issue_ref,
                agent.as_str(),
                now_s,
                lease_until.timestamp(),
                pr_url
            ],
        )?;
        let claim = Claim {
            issue: issue.clone(),
            agent: agent.clone(),
            claimed_at: from_unix(now_s)?,
            lease_until: from_unix(lease_until.timestamp())?,
            status: ClaimStatus::Submitted,
            branch: None,
            pr_url: Some(pr_url.to_owned()),
        };
        tx.commit()?;
        Ok(Recovery::Recovered { claim })
    }

    /// Releases `agent`'s live (active or submitted) claim. Returns false if it
    /// held none. An already expired lease counts as not held (it is marked expired).
    pub fn release_claim(
        &mut self,
        issue: &IssueRef,
        agent: &AgentId,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let now_s = now.timestamp();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_stale(&tx, now_s)?;
        let changed = tx.execute(
            &format!(
                "UPDATE claims SET status = 'released', updated_at = ?3
                 WHERE issue_ref = ?1 AND agent_id = ?2 AND status IN {LIVE}"
            ),
            params![issue.to_string(), agent.as_str(), now_s],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// The unexpired live (active or submitted) claim on `issue`, if any.
    pub fn active_claim(&self, issue: &IssueRef, now: DateTime<Utc>) -> Result<Option<Claim>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {CLAIM_COLUMNS} FROM claims
                     WHERE issue_ref = ?1 AND status IN {LIVE} AND lease_until > ?2"
                ),
                params![issue.to_string(), now.timestamp()],
                claim_from_row,
            )
            .optional()?
            .map(ClaimRow::into_claim)
            .transpose()
    }

    /// Live (active and submitted) claims, optionally for one agent.
    pub fn claims(&self, agent: Option<&AgentId>, now: DateTime<Utc>) -> Result<Vec<Claim>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {CLAIM_COLUMNS} FROM claims
             WHERE status IN {LIVE} AND lease_until > ?1 AND (?2 IS NULL OR agent_id = ?2)
             ORDER BY lease_until, issue_ref"
        ))?;
        let rows = statement
            .query_map(
                params![now.timestamp(), agent.map(AgentId::as_str)],
                claim_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(ClaimRow::into_claim).collect()
    }

    /// Claims in `status`, optionally for one agent, without writing anything.
    ///
    /// The status is the effective one at `now`: a live claim whose lease
    /// lapsed counts as `expired` even before a write marks it so. Live
    /// statuses are ordered by `lease_until` (like [`Store::claims`]);
    /// `released` newest first by release time, `expired` by lease end.
    pub fn claims_by_status(
        &self,
        agent: Option<&AgentId>,
        status: &ClaimStatus,
        now: DateTime<Utc>,
    ) -> Result<Vec<Claim>> {
        // Ended claims, newest end first. A release ends at its write
        // (`updated_at`). An expiry ends at `lease_until`, whether the row was
        // already rewritten to 'expired' (later) or not yet.
        let order = match status {
            status if status.is_live() => "lease_until, issue_ref",
            ClaimStatus::Expired => "lease_until DESC, id DESC",
            _ => "updated_at DESC, id DESC",
        };
        let mut statement = self.conn.prepare(&format!(
            "SELECT issue_ref, agent_id, claimed_at, lease_until, effective, branch, pr_url
             FROM (
                 SELECT *, CASE WHEN status IN {LIVE} AND lease_until <= ?1 THEN 'expired'
                                ELSE status END AS effective
                 FROM claims
             )
             WHERE effective = ?2 AND (?3 IS NULL OR agent_id = ?3)
             ORDER BY {order}"
        ))?;
        let rows = statement
            .query_map(
                params![now.timestamp(), status.as_str(), agent.map(AgentId::as_str)],
                claim_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(ClaimRow::into_claim).collect()
    }

    /// The most recent claim on `issue` (largest id), whoever held it, with
    /// its effective status at `now` (a lapsed live lease counts as
    /// `expired`, as in [`Store::claims_by_status`]). Read-only.
    pub fn latest_claim(&self, issue: &IssueRef, now: DateTime<Utc>) -> Result<Option<Claim>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT issue_ref, agent_id, claimed_at, lease_until,
                            CASE WHEN status IN {LIVE} AND lease_until <= ?2 THEN 'expired'
                                 ELSE status END,
                            branch, pr_url
                     FROM claims WHERE issue_ref = ?1 ORDER BY id DESC LIMIT 1"
                ),
                params![issue.to_string(), now.timestamp()],
                claim_from_row,
            )
            .optional()?
            .map(ClaimRow::into_claim)
            .transpose()
    }

    /// The newest `limit` claims on `issue`, oldest first, whoever held them,
    /// with their effective status at `now` (as [`Store::latest_claim`]).
    /// `released_at` is the release write (`updated_at`, which nothing
    /// rewrites once a claim is released); other claims have none. Read-only.
    pub fn claim_history(
        &self,
        issue: &IssueRef,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ClaimRecord>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT issue_ref, agent_id, claimed_at, lease_until,
                    CASE WHEN status IN {LIVE} AND lease_until <= ?2 THEN 'expired'
                         ELSE status END,
                    branch, pr_url,
                    CASE WHEN status = 'released' THEN updated_at END
             FROM claims WHERE issue_ref = ?1 ORDER BY id DESC LIMIT ?3"
        ))?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement
            .query_map(params![issue.to_string(), now.timestamp(), limit], |row| {
                Ok((claim_from_row(row)?, row.get::<_, Option<i64>>(7)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .rev()
            .map(|(row, released_at)| {
                Ok(ClaimRecord {
                    claim: row.into_claim()?,
                    released_at: released_at.map(from_unix).transpose()?,
                })
            })
            .collect()
    }

    /// Marks live leases past `lease_until` as expired; returns how many.
    pub fn expire_claims(&mut self, now: DateTime<Utc>) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let expired = expire_stale(&tx, now.timestamp())?;
        tx.commit()?;
        Ok(expired)
    }

    /// Appends a gate result with its evidence snapshot (the whole report as JSON).
    pub fn log_gate(&mut self, report: &GateReport) -> Result<()> {
        let verdict = serde_json::to_value(report.verdict)?;
        self.conn.execute(
            "INSERT INTO gate_log (kind, issue_ref, agent_id, verdict, reasons_json, snapshot_json, as_of)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                report.kind.as_str(),
                report.issue.to_string(),
                report.agent.as_str(),
                verdict.as_str().unwrap_or_default(),
                serde_json::to_string(&report.blocked_by)?,
                serde_json::to_string(report)?,
                report.as_of.timestamp(),
            ],
        )?;
        Ok(())
    }

    /// Logged gate reports for `issue` (or all), oldest first, from their snapshots.
    pub fn gate_reports(&self, issue: Option<&IssueRef>) -> Result<Vec<GateReport>> {
        let mut statement = self.conn.prepare(
            "SELECT snapshot_json FROM gate_log
             WHERE (?1 IS NULL OR issue_ref = ?1) ORDER BY id",
        )?;
        let rows = statement
            .query_map(params![issue.map(ToString::to_string)], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.iter()
            .map(|json| serde_json::from_str(json).context("stored gate report"))
            .collect()
    }

    /// `gate log`: the newest `limit` gate decisions for `issue` (or all),
    /// newest first. The evidence snapshot is read and attached only when
    /// `full`; otherwise only its `error` field is extracted (in SQL, as text
    /// whatever its JSON type, so one odd row never fails the listing).
    pub fn gate_log(
        &self,
        issue: Option<&IssueRef>,
        limit: usize,
        full: bool,
    ) -> Result<Vec<GateLogEntry>> {
        // A corrupt snapshot lists without `report` rather than failing the log.
        let snapshot = if full {
            "CASE WHEN json_valid(snapshot_json) THEN snapshot_json END"
        } else {
            "NULL"
        };
        let mut statement = self.conn.prepare(&format!(
            "SELECT id, kind, issue_ref, agent_id, verdict, reasons_json, as_of,
                    CASE WHEN json_valid(snapshot_json)
                         THEN CAST(json_extract(snapshot_json, '$.error') AS TEXT) END,
                    {snapshot}
             FROM gate_log
             WHERE (?1 IS NULL OR issue_ref = ?1)
             ORDER BY id DESC LIMIT ?2"
        ))?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement
            .query_map(params![issue.map(ToString::to_string), limit], |row| {
                Ok(GateLogRow {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    issue: row.get(2)?,
                    agent: row.get(3)?,
                    verdict: row.get(4)?,
                    reasons: row.get(5)?,
                    as_of: row.get(6)?,
                    error: row.get(7)?,
                    snapshot: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(GateLogRow::into_entry).collect()
    }

    /// `status`: `agent`'s newest gate decision on `issue`, as [`Store::gate_log`]
    /// lists it without `full` (`report` is `None`; only the snapshot's
    /// `error` is extracted). Other agents' rows are never read.
    pub fn last_gate(&self, issue: &IssueRef, agent: &AgentId) -> Result<Option<GateLogEntry>> {
        self.newest_gate(issue, Some(agent))
    }

    /// `issue show`: the newest gate decision on `issue` by any agent, as
    /// [`Store::last_gate`] reads it (no snapshot). Read-only.
    pub fn latest_gate(&self, issue: &IssueRef) -> Result<Option<GateLogEntry>> {
        self.newest_gate(issue, None)
    }

    fn newest_gate(
        &self,
        issue: &IssueRef,
        agent: Option<&AgentId>,
    ) -> Result<Option<GateLogEntry>> {
        self.conn
            .query_row(
                "SELECT id, kind, issue_ref, agent_id, verdict, reasons_json, as_of,
                        CASE WHEN json_valid(snapshot_json)
                             THEN CAST(json_extract(snapshot_json, '$.error') AS TEXT) END
                 FROM gate_log
                 WHERE issue_ref = ?1 AND (?2 IS NULL OR agent_id = ?2)
                 ORDER BY id DESC LIMIT 1",
                params![issue.to_string(), agent.map(AgentId::as_str)],
                |row| {
                    Ok(GateLogRow {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        issue: row.get(2)?,
                        agent: row.get(3)?,
                        verdict: row.get(4)?,
                        reasons: row.get(5)?,
                        as_of: row.get(6)?,
                        error: row.get(7)?,
                        snapshot: None,
                    })
                },
            )
            .optional()?
            .map(GateLogRow::into_entry)
            .transpose()
    }
}

/// Raw `gate_log` columns; converted outside rusqlite so errors keep context.
struct GateLogRow {
    id: i64,
    kind: String,
    issue: String,
    agent: String,
    verdict: String,
    reasons: String,
    as_of: i64,
    error: Option<String>,
    snapshot: Option<String>,
}

impl GateLogRow {
    fn into_entry(self) -> Result<GateLogEntry> {
        let id = self.id;
        let reasons: Vec<GateFinding> = serde_json::from_str(&self.reasons)
            .with_context(|| format!("stored gate_log {id} reasons"))?;
        // `--full` only: a snapshot SQLite accepts but serde_json cannot read
        // (e.g. nested past its recursion limit) is omitted; the row still lists.
        let report = self
            .snapshot
            .and_then(|json| serde_json::from_str(&json).ok());
        Ok(GateLogEntry {
            id,
            kind: self.kind,
            issue: self
                .issue
                .parse()
                .with_context(|| format!("stored gate_log {id} issue {:?}", self.issue))?,
            agent: self
                .agent
                .parse()
                .with_context(|| format!("stored gate_log {id} agent {:?}", self.agent))?,
            verdict: self.verdict,
            reasons,
            error: self.error,
            as_of: from_unix(self.as_of)?,
            report,
        })
    }
}
