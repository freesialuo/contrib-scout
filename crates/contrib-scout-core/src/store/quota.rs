//! `quota`, `request_log`, `rate_pauses` (§6, §9). Step 2 owns this file.
//!
//! `quota` holds the newest `x-ratelimit-*` observation per resource;
//! `request_log` has one row per request any agent sent (or is about to send),
//! which is what the all-agent per-minute / per-hour windows count;
//! `rate_pauses` holds the server-requested pause per resource that every
//! agent must honour (see [`MAX_SHARED_PAUSE`] for the accepted range).

use super::{from_unix, Store};
use crate::config::WindowLimits;
use crate::coordinator::{QuotaSnapshot, RatePause, Resource, MAX_SHARED_PAUSE};
use crate::error::{Result, ScoutError};
use crate::models::AgentId;
use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

/// What [`Store::reserve_requests`] granted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reserved {
    /// The new `request_log` rows, to settle with [`Store::settle_requests`].
    pub ids: Vec<i64>,
    /// An unexpired shared pause for the resource: nothing may be sent before
    /// it ends. If the caller gives up instead of waiting, it settles `ids`
    /// as never sent.
    pub pause: Option<RatePause>,
}

/// Requests one agent logged in the all-agent windows (see
/// [`Store::requests_by_agent`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentUsage {
    /// The `request_log.agent_id`; `None` for requests sent without an agent.
    pub agent: Option<String>,
    pub last_minute: u32,
    pub last_hour: u32,
}

/// The last observed `remaining` for `resource` minus the requests reserved
/// since that observation and still in flight, with the snapshot's
/// `reset_at` (Unix seconds); `None` when no snapshot was observed.
///
/// In-flight requests (status `NULL`; failed sends are settled as 0 and
/// unsent ones deleted) are not in `remaining` yet. One statement, so the
/// snapshot and the count are read consistently.
fn estimated_remaining(conn: &Connection, resource: Resource) -> Result<Option<(u32, i64)>> {
    let row: Option<(u32, i64, u32)> = conn
        .query_row(
            "SELECT remaining, reset_at,
                    (SELECT COUNT(*) FROM request_log
                     WHERE request_log.resource = quota.resource
                       AND status IS NULL AND at >= quota.observed_at)
             FROM quota WHERE resource = ?1",
            params![resource.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(row.map(|(remaining, reset_at, in_flight)| (remaining.saturating_sub(in_flight), reset_at)))
}

/// Whether a snapshot resetting at `reset_at` (Unix seconds) still limits
/// requests at `now`; once its reset has passed it is stale and ignored.
fn reserve_applies(reset_at: i64, now: DateTime<Utc>) -> bool {
    reset_at > now.timestamp()
}

/// `instant` as Unix seconds, rounded up (a stored pause may end late, never early).
fn ceil_seconds(instant: DateTime<Utc>) -> i64 {
    instant
        .timestamp()
        .saturating_add(i64::from(instant.timestamp_subsec_nanos() > 0))
}

/// The latest `blocked_until` (Unix seconds) accepted at `now`.
fn pause_bound(now: DateTime<Utc>) -> i64 {
    let max = TimeDelta::from_std(MAX_SHARED_PAUSE).unwrap_or(TimeDelta::hours(1));
    now.checked_add_signed(max).map_or(i64::MAX, ceil_seconds)
}

/// The unexpired, in-range pause for `resource` at `now`, if any.
fn active_pause(
    conn: &Connection,
    resource: Resource,
    now: DateTime<Utc>,
) -> Result<Option<RatePause>> {
    let row: Option<(i64, u16, i64)> = conn
        .query_row(
            "SELECT blocked_until, status, set_at FROM rate_pauses
             WHERE resource = ?1 AND blocked_until > ?2 AND blocked_until <= ?3",
            params![resource.as_str(), now.timestamp(), pause_bound(now)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(blocked_until, status, set_at)| {
        Ok(RatePause {
            resource,
            blocked_until: from_unix(blocked_until)?,
            status,
            set_at: from_unix(set_at)?,
        })
    })
    .transpose()
}

impl Store {
    /// Shares a server-requested pause for `resource` until `until` (stored
    /// rounded up to the second and clamped to `now` + [`MAX_SHARED_PAUSE`]).
    ///
    /// One atomic upsert that keeps the later instant: a shorter pause never
    /// shortens a stored one, whatever order agents write in. A stored value
    /// beyond the accepted range (see [`Store::rate_pause`]) is replaced. An
    /// `until` that is not after `now` records nothing.
    pub fn record_pause(
        &mut self,
        resource: Resource,
        until: DateTime<Utc>,
        status: u16,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if until <= now {
            return Ok(());
        }
        let bound = pause_bound(now);
        let blocked_until = ceil_seconds(until).min(bound);
        self.conn.execute(
            "INSERT INTO rate_pauses (resource, blocked_until, status, set_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(resource) DO UPDATE SET
                 blocked_until = excluded.blocked_until,
                 status = excluded.status,
                 set_at = excluded.set_at
             WHERE excluded.blocked_until > rate_pauses.blocked_until
                OR rate_pauses.blocked_until > ?5",
            params![
                resource.as_str(),
                blocked_until,
                status,
                now.timestamp(),
                bound
            ],
        )?;
        Ok(())
    }

    /// The shared pause for `resource` in force at `now`: `None` once it has
    /// passed, and also when it ends more than [`MAX_SHARED_PAUSE`] after
    /// `now` (clock skew between agents, or a damaged row), so a pause can
    /// never block a resource indefinitely.
    pub fn rate_pause(&self, resource: Resource, now: DateTime<Utc>) -> Result<Option<RatePause>> {
        active_pause(&self.conn, resource, now)
    }

    /// Every shared pause in force at `now` (see [`Store::rate_pause`]).
    pub fn rate_pauses(&self, now: DateTime<Utc>) -> Result<Vec<RatePause>> {
        let mut pauses = Vec::new();
        for resource in Resource::ALL {
            if let Some(pause) = self.rate_pause(resource, now)? {
                pauses.push(pause);
            }
        }
        Ok(pauses)
    }

    /// Records the newest `x-ratelimit-*` observation (older ones never overwrite newer).
    ///
    /// "Newer" means a later reset window, or the same window observed at the
    /// same time or later. Within one second the smaller `remaining` wins, since
    /// responses can arrive out of order.
    pub fn record_quota(&mut self, snapshot: &QuotaSnapshot) -> Result<()> {
        self.conn.execute(
            "INSERT INTO quota (resource, limit_total, remaining, reset_at, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(resource) DO UPDATE SET
                 limit_total = excluded.limit_total,
                 remaining = excluded.remaining,
                 reset_at = excluded.reset_at,
                 observed_at = excluded.observed_at
             WHERE excluded.reset_at > quota.reset_at
                OR (excluded.reset_at = quota.reset_at AND (
                        excluded.observed_at > quota.observed_at
                     OR (excluded.observed_at = quota.observed_at
                         AND excluded.remaining <= quota.remaining)))",
            params![
                snapshot.resource.as_str(),
                snapshot.limit,
                snapshot.remaining,
                snapshot.reset_at.timestamp(),
                snapshot.observed_at.timestamp(),
            ],
        )?;
        Ok(())
    }

    pub fn quota(&self, resource: Resource) -> Result<Option<QuotaSnapshot>> {
        let row = self
            .conn
            .query_row(
                "SELECT limit_total, remaining, reset_at, observed_at FROM quota WHERE resource = ?1",
                params![resource.as_str()],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(limit, remaining, reset_at, observed_at)| {
            Ok(QuotaSnapshot {
                resource,
                limit,
                remaining,
                reset_at: from_unix(reset_at)?,
                observed_at: from_unix(observed_at)?,
            })
        })
        .transpose()
    }

    pub fn quotas(&self) -> Result<Vec<QuotaSnapshot>> {
        let mut snapshots = Vec::new();
        for resource in Resource::ALL {
            if let Some(snapshot) = self.quota(resource)? {
                snapshots.push(snapshot);
            }
        }
        Ok(snapshots)
    }

    /// Appends one request to the all-agent window log.
    pub fn log_request(
        &mut self,
        resource: Resource,
        agent: Option<&AgentId>,
        status: Option<u16>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO request_log (at, resource, agent_id, status) VALUES (?1, ?2, ?3, ?4)",
            params![
                at.timestamp(),
                resource.as_str(),
                agent.map(AgentId::as_str),
                status
            ],
        )?;
        Ok(())
    }

    /// Requests logged at or after `since`; `None` counts every resource.
    pub fn requests_since(&self, resource: Option<Resource>, since: DateTime<Utc>) -> Result<u32> {
        let count = match resource {
            Some(resource) => self.conn.query_row(
                "SELECT COUNT(*) FROM request_log WHERE resource = ?1 AND at >= ?2",
                params![resource.as_str(), since.timestamp()],
                |row| row.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM request_log WHERE at >= ?1",
                params![since.timestamp()],
                |row| row.get(0),
            )?,
        };
        Ok(count)
    }

    /// Deletes rows older than `before`; returns how many.
    pub fn prune_request_log(&mut self, before: DateTime<Utc>) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM request_log WHERE at < ?1",
            params![before.timestamp()],
        )?)
    }

    /// Atomically checks the shared quota and the all-agent windows, then logs
    /// `n` pending requests (status `NULL`) for `agent`. Returns the new
    /// `request_log` row ids, to be settled with [`Store::settle_requests`],
    /// and any shared server pause for `resource` still in force
    /// ([`Store::rate_pause`]), read in the same transaction; expired or
    /// out-of-range pause rows are deleted on the way.
    ///
    /// Runs in one IMMEDIATE transaction, so two processes cannot both take the
    /// last slot of a window. Refusals:
    /// - [`ScoutError::QuotaReserved`] when the last observed `remaining`, minus
    ///   the requests of this resource reserved since that observation and
    ///   still in flight, is at or below `reserve` and its `reset_at` is still
    ///   in the future (a snapshot whose reset has passed is stale and ignored).
    ///   This is an estimate: in-flight requests reserved before the snapshot
    ///   was observed, and the one-second resolution of the timestamps, are not
    ///   accounted for, so concurrent agents can overshoot the reserve by
    ///   about the number of requests in flight at once. The per-minute /
    ///   per-hour windows bound that overshoot;
    /// - [`ScoutError::WindowLimit`] when `n` more requests would exceed the
    ///   per-minute or per-hour limit over all resources, or the search
    ///   per-minute limit for [`Resource::Search`].
    pub fn reserve_requests(
        &mut self,
        resource: Resource,
        n: u32,
        agent: Option<&AgentId>,
        reserve: u32,
        windows: WindowLimits,
        now: DateTime<Utc>,
    ) -> Result<Reserved> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Lazily drop a pause that has passed or lies beyond the accepted
        // range (rolled back with the rest if the reservation is refused).
        tx.execute(
            "DELETE FROM rate_pauses
             WHERE resource = ?1 AND (blocked_until <= ?2 OR blocked_until > ?3)",
            params![resource.as_str(), now.timestamp(), pause_bound(now)],
        )?;
        let pause = active_pause(&tx, resource, now)?;
        // Re-read inside the write lock so the check and the insert are atomic.
        // In-flight requests are estimated as in `estimated_remaining`; older
        // ones and the per-second granularity of `observed_at` can still slip
        // through, and the all-agent windows below bound that.
        if let Some((remaining, reset_at)) = estimated_remaining(&tx, resource)? {
            if reserve_applies(reset_at, now) && remaining <= reserve {
                return Err(ScoutError::QuotaReserved {
                    resource,
                    remaining,
                    reserve,
                    reset_at: DateTime::from_timestamp(reset_at, 0),
                }
                .into());
            }
        }

        // Inclusive, as in `requests_since` (what `quota` shows): with
        // whole-second timestamps a row at the edge may be under a minute old.
        let count = |since: DateTime<Utc>, only: Option<Resource>| -> rusqlite::Result<u32> {
            match only {
                Some(resource) => tx.query_row(
                    "SELECT COUNT(*) FROM request_log WHERE resource = ?1 AND at >= ?2",
                    params![resource.as_str(), since.timestamp()],
                    |row| row.get(0),
                ),
                None => tx.query_row(
                    "SELECT COUNT(*) FROM request_log WHERE at >= ?1",
                    params![since.timestamp()],
                    |row| row.get(0),
                ),
            }
        };
        let minute_ago = now - TimeDelta::minutes(1);
        let hour_ago = now - TimeDelta::hours(1);
        // (window, the one resource it counts or `None` for all, limit, used)
        let mut checks = vec![
            ("minute", None, windows.per_minute, count(minute_ago, None)?),
            ("hour", None, windows.per_hour, count(hour_ago, None)?),
        ];
        if resource == Resource::Search {
            checks.push((
                "minute",
                Some(Resource::Search),
                windows.search_per_minute,
                count(minute_ago, Some(Resource::Search))?,
            ));
        }
        for (window, scope, limit, used) in checks {
            if used.saturating_add(n) > limit {
                return Err(ScoutError::WindowLimit {
                    scope,
                    window,
                    limit,
                    used,
                }
                .into());
            }
        }

        let mut ids = Vec::with_capacity(n as usize);
        for _ in 0..n {
            tx.execute(
                "INSERT INTO request_log (at, resource, agent_id, status) VALUES (?1, ?2, ?3, NULL)",
                params![now.timestamp(), resource.as_str(), agent.map(AgentId::as_str)],
            )?;
            ids.push(tx.last_insert_rowid());
        }
        tx.commit()?;
        Ok(Reserved { ids, pause })
    }

    /// Fills in the HTTP status of requests logged by [`Store::reserve_requests`]
    /// (`0` when sent but no response was obtained), so they no longer count
    /// as in flight. `None` means the requests were never sent: their rows are
    /// deleted and free their window slots.
    pub fn settle_requests(&mut self, ids: &[i64], status: Option<u16>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for id in ids {
            match status {
                Some(status) => tx.execute(
                    "UPDATE request_log SET status = ?2 WHERE id = ?1",
                    params![id, status],
                )?,
                None => tx.execute("DELETE FROM request_log WHERE id = ?1", params![id])?,
            };
        }
        tx.commit()?;
        Ok(())
    }

    /// Requests each agent logged in the last minute and the last hour before
    /// `now`, pending reservations included, with the window boundary of
    /// [`Store::requests_since`] (`at >= now - window`, whole seconds), so
    /// the per-agent sums equal the all-agent window counts. Agents without
    /// a request in the last hour are left out. Sorted by `last_hour`
    /// descending, then by agent, requests without an agent last.
    pub fn requests_by_agent(&self, now: DateTime<Utc>) -> Result<Vec<AgentUsage>> {
        let minute_ago = (now - TimeDelta::minutes(1)).timestamp();
        let hour_ago = (now - TimeDelta::hours(1)).timestamp();
        let mut statement = self.conn.prepare(
            "SELECT agent_id, SUM(at >= ?1), COUNT(*) FROM request_log
             WHERE at >= ?2
             GROUP BY agent_id
             ORDER BY COUNT(*) DESC, agent_id IS NULL, agent_id",
        )?;
        let rows = statement.query_map(params![minute_ago, hour_ago], |row| {
            Ok(AgentUsage {
                agent: row.get(0)?,
                last_minute: row.get(1)?,
                last_hour: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Headroom above `reserve` for `resource` at `now`, as the quota-reserve
    /// check of [`Store::reserve_requests`] sees it: the last observed
    /// `remaining`, minus requests in flight since that observation, minus
    /// `reserve`, floored at 0. `None` when that check does not apply: no
    /// snapshot was observed, or its reset has passed. So a one-request
    /// reservation passes the reserve check exactly when this is `None` or
    /// above 0 (the all-agent windows can still refuse it). Reads only.
    pub fn usable(
        &self,
        resource: Resource,
        reserve: u32,
        now: DateTime<Utc>,
    ) -> Result<Option<u32>> {
        Ok(estimated_remaining(&self.conn, resource)?
            .filter(|&(_, reset_at)| reserve_applies(reset_at, now))
            .map(|(remaining, _)| remaining.saturating_sub(reserve)))
    }
}
