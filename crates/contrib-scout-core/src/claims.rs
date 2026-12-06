//! Claim service over the [`Coordinator`] (§9).
//! Claims are local only — never written to GitHub. Default lease 48h
//! (`claim_lease`); a passing `gate start`, `claim renew` or `claim submit`
//! extends it; expired leases are released automatically (marked `expired` on
//! the next write). `active` and `submitted` claims are both live: they hold
//! the issue against other agents until released or lapsed.
//!
//! A submitted claim that lapsed while its PR was under review can be
//! recovered: `gate start` does not count the agent's own open PR (the
//! lapsed claim's `pr_url`, authored by the authenticated GitHub user) as
//! `pr_exists`, re-acquires the claim and restores it to `submitted` with the
//! same `pr_url` ([`ClaimService::lapsed_submission`]).

use crate::coordinator::Coordinator;
use crate::error::{Result, ScoutError};
use crate::models::{AgentId, Claim, ClaimOutcome, ClaimStatus, IssueRef, RepoName};
use crate::store::claims::Recovery;
use crate::store::{SharedStore, Store};
use chrono::{DateTime, TimeDelta, Utc};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

pub struct ClaimService {
    pub coordinator: Arc<dyn Coordinator>,
    pub store: SharedStore,
    pub lease: Duration,
}

/// `now + lease`, saturating.
pub fn lease_end(now: DateTime<Utc>, lease: Duration) -> DateTime<Utc> {
    TimeDelta::from_std(lease)
        .ok()
        .and_then(|lease| now.checked_add_signed(lease))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

impl ClaimService {
    pub fn new(coordinator: Arc<dyn Coordinator>, store: SharedStore, lease: Duration) -> Self {
        Self {
            coordinator,
            store,
            lease,
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Acquire or renew (used by `gate start`). Atomic across processes.
    pub fn acquire(&self, issue: &IssueRef, agent: &AgentId) -> Result<ClaimOutcome> {
        self.coordinator.claim(issue, agent, self.lease)
    }

    /// `claim renew`: fails with `ScoutError::NotFound` if `agent` holds no active claim.
    pub fn renew(&self, issue: &IssueRef, agent: &AgentId) -> Result<Claim> {
        self.extend(issue, agent, None)
    }

    /// `gate pr --branch`: renews the held claim and records the PR head branch.
    pub fn record_branch(&self, issue: &IssueRef, agent: &AgentId, branch: &str) -> Result<Claim> {
        self.extend(issue, agent, Some(branch))
    }

    fn extend(&self, issue: &IssueRef, agent: &AgentId, branch: Option<&str>) -> Result<Claim> {
        let now = Utc::now();
        let mut store = self.store();
        let held = store
            .active_claim(issue, now)?
            .filter(|claim| &claim.agent == agent);
        if held.is_none() {
            return Err(not_held(issue, agent));
        }
        match store.claim_issue(issue, agent, now, lease_end(now, self.lease), branch)? {
            ClaimOutcome::Renewed { claim } | ClaimOutcome::Acquired { claim } => Ok(claim),
            ClaimOutcome::HeldByOther { .. } => Err(not_held(issue, agent)),
        }
    }

    /// `claim submit`: the holder records its PR. Marks the claim `submitted`
    /// and restarts the lease at `now + lease`; the claim stays live (it keeps
    /// blocking other agents, can be renewed or released) and lapses like any
    /// other once the lease ends. `pr_url` must be a github.com pull request
    /// URL (any repository; see [`canonical_pr_url`]), else `ScoutError::Usage`.
    /// Fails with `ScoutError::NotFound` if `agent` holds no live claim.
    pub fn submit(&self, issue: &IssueRef, agent: &AgentId, pr_url: &str) -> Result<Claim> {
        let pr_url = canonical_pr_url(pr_url)?;
        let now = Utc::now();
        self.store()
            .submit_claim(issue, agent, now, lease_end(now, self.lease), &pr_url)?
            .ok_or_else(|| not_held(issue, agent))
    }

    /// `claim release`. Returns false when `agent` held no live claim.
    pub fn release(&self, issue: &IssueRef, agent: &AgentId) -> Result<bool> {
        self.store().release_claim(issue, agent, Utc::now())
    }

    /// `claim list`: live (active and submitted) claims, optionally for one agent.
    pub fn list(&self, agent: Option<&AgentId>) -> Result<Vec<Claim>> {
        self.store().claims(agent, Utc::now())
    }

    /// `claim list --status`: claims in one effective status (a lapsed lease
    /// counts as `expired`), optionally for one agent. Read-only.
    pub fn list_status(&self, agent: Option<&AgentId>, status: &ClaimStatus) -> Result<Vec<Claim>> {
        self.store().claims_by_status(agent, status, Utc::now())
    }

    /// The unexpired claim on `issue`, whoever holds it.
    pub fn active(&self, issue: &IssueRef) -> Result<Option<Claim>> {
        self.store().active_claim(issue, Utc::now())
    }

    /// `gate start` recovery: the claim `agent` recorded a PR on with `claim
    /// submit` and then let lapse, when it is the most recent claim on
    /// `issue` (no other claim, by anyone, came after it). A released claim,
    /// a lapsed claim without a PR, or one superseded by another claim is not
    /// returned. Read-only.
    pub fn lapsed_submission(&self, issue: &IssueRef, agent: &AgentId) -> Result<Option<Claim>> {
        Ok(self
            .store()
            .latest_claim(issue, Utc::now())?
            .filter(|claim| {
                &claim.agent == agent
                    && claim.status == ClaimStatus::Expired
                    && claim.pr_url.is_some()
            }))
    }

    /// `gate start` recovery of `expected` (as [`ClaimService::lapsed_submission`]
    /// returned it): re-validated and restored to `submitted` with its
    /// `pr_url` in one transaction, or nothing is written; see
    /// [`Store::recover_submitted_claim`].
    pub fn recover(&self, issue: &IssueRef, agent: &AgentId, expected: &Claim) -> Result<Recovery> {
        let now = Utc::now();
        self.store().recover_submitted_claim(
            issue,
            agent,
            expected,
            now,
            lease_end(now, self.lease),
        )
    }

    /// `gate pr`: the unexpired claim held by `agent`, if any.
    pub fn held_by(&self, issue: &IssueRef, agent: &AgentId) -> Result<Option<Claim>> {
        Ok(self.active(issue)?.filter(|claim| &claim.agent == agent))
    }
}

fn not_held(issue: &IssueRef, agent: &AgentId) -> anyhow::Error {
    ScoutError::NotFound {
        what: format!("an active claim on {issue} held by {agent}"),
    }
    .into()
}

/// Validates a `claim submit --pr` URL and returns its canonical form,
/// `https://github.com/{owner}/{repo}/pull/{N}`.
///
/// Requires `https`, the host issues live on (`github.com`, or `www.github.com`
/// as issue refs accept; no credentials or port) and a `/{owner}/{repo}/pull/{N}` path with a valid owner, repository
/// and positive number no greater than `i64::MAX` (the store's integer
/// range, as for issue numbers). Anything after the number (`/files`, a query, a
/// fragment) is dropped, so a URL copied from the browser works. The PR may be
/// in any repository: it normally lives in the issue's (forks open PRs
/// against upstream), but fixes from another repository are legitimate, and
/// the live `gate pr` check sees the linked PR either way.
pub fn canonical_pr_url(input: &str) -> Result<String> {
    let input = input.trim();
    let invalid = |why: &str| -> anyhow::Error {
        ScoutError::Usage(format!(
            "--pr must be a GitHub pull request URL like https://github.com/owner/repo/pull/123 ({why}), got {input:?}"
        ))
        .into()
    };
    let url = reqwest::Url::parse(input).map_err(|_| invalid("not a URL"))?;
    if url.scheme() != "https" {
        return Err(invalid("must be https"));
    }
    if !matches!(url.host_str(), Some("github.com" | "www.github.com"))
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid("must be on github.com"));
    }
    let mut segments = url.path_segments().ok_or_else(|| invalid("no path"))?;
    let (Some(owner), Some(name), Some("pull"), Some(number)) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return Err(invalid("expected /owner/repo/pull/N"));
    };
    let repo = RepoName::new(owner, name).map_err(|e| invalid(&e.reason))?;
    let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    let number = match number.parse::<u64>() {
        Ok(n) if n > 0 && digits => n,
        // All digits but past u64: as out of range as past i64 below.
        Err(_) if digits => u64::MAX,
        _ => return Err(invalid("the PR number must be a positive integer")),
    };
    // The store's integer range, as for issue numbers.
    if i64::try_from(number).is_err() {
        return Err(invalid(&format!(
            "the PR number must be at most {}",
            i64::MAX
        )));
    }
    Ok(format!("https://github.com/{repo}/pull/{number}"))
}
