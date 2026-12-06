//! Incremental issue index (§1, §6, §7). Step 5 owns this file.
//!
//! # Sync
//! One pass lists `GET /repos/{o}/{r}/issues?sort=updated&direction=asc&per_page=100`
//! until the end or until the request budget / shared quota / network stops
//! it. PRs (items with a `pull_request` key) are skipped. Only index fields
//! are stored; bodies are fetched on demand.
//!
//! - The first pass of a repository lists `state=open` without `since` (no full
//!   history scan of large repositories, §1). Later passes list `state=all` with
//!   `since = watermark - index_overlap`, so closures and edits are picked up.
//! - Paging is keyset-style, not by page number. Page numbers over
//!   `sort=updated` shift while the pass runs: an item updated mid-pass moves to
//!   the end, every later item moves one slot up, and the item that slid onto an
//!   already-read page would be skipped for good. So after each page the next
//!   request is page 1 again with `since = max updated_at seen` (inclusive, so
//!   items at that exact time come back and are deduplicated by number and
//!   `updated_at`). A page-1 answer is always a consistent prefix of the
//!   remaining items. Only when a page makes no progress (no item newer than
//!   the `since` it was asked with, e.g. more than a page of items share one
//!   timestamp) is its `Link: rel="next"` page followed instead. Page numbers
//!   only skip an item when the listing shifts while the pass pages through
//!   it, and every skipped item is at or after that `since`. With `state=all`
//!   a shift comes from an update, and the updated item comes back at the end
//!   of the listing, which a completed pass reads: so a completed pass that
//!   saw no stored item come back with a newer `updated_at` skipped nothing
//!   and advances normally (pinning it instead would make every later pass
//!   re-list the same cluster, forever). A pass that stopped early, saw an
//!   item move, or lists `state=open` (a closed issue leaves without coming
//!   back) keeps its watermark at the one the pass started from (on a first
//!   pass: the `since` of that request), so the next pass reads the cluster
//!   again. A deletion or transfer mid-pass also shifts the listing and
//!   cannot be seen; that window is the seconds spent paging a cluster.
//! - Because every keyset page is a prefix in ascending `updated_at` order,
//!   after any page every item updated before the largest `updated_at` seen so
//!   far is stored. An interrupted pass therefore checkpoints `since = max
//!   updated_at seen` (never moving backwards) and is marked `partial`; the
//!   next run resumes from there and ignores the TTL.
//! - A completed pass sets the watermark to the time its earliest run
//!   *started* (local clock), unless it keeps a pin from `Link` pages (above).
//!   Anything updated while the pass was running, or
//!   while it was interrupted, is newer than that and is listed again by the
//!   next pass; `index_overlap` (default 10m) absorbs clock skew between this
//!   machine and GitHub. Using the start time rather than the newest
//!   `updated_at` seen keeps `since` tight for quiet repositories.
//! - `Default` sends nothing when the last complete pass started within
//!   `issue_index_ttl`; `Fresh` ignores the TTL; `Offline` never sends.
//! - One process syncs a repository at a time (`Store::lock_scope`, exact per
//!   repository: a sync of another repository is not held up by it, beyond
//!   one retry while it takes or releases a pooled lock file); a second
//!   one waits up to `lock_wait` and then re-checks the TTL. It polls the lock
//!   without holding the store mutex, so its other threads keep the database.
//! - List pages are sent uncached (`Gateway::send`): their `since` changes on
//!   every pass, so conditional caching would only grow `http_cache`.
//!
//! # Full re-listing (`sync --full`)
//! [`GitHubIndexer::sync_full`] lists `state=open` without `since`, keyset
//! paged as above, and rewrites every listed row, which fills `body_excerpt`
//! in rows indexed before excerpts existed (`store::issues::body_indexed`).
//! It ignores the TTL. On a repository whose first pass never completed it
//! is that first pass. Otherwise it is a separate pass beside the
//! incremental one and never moves `since`: a `state=open` listing cannot
//! see closures, so a watermark moved by it would make the next incremental
//! pass skip them. It leaves `since`, `partial`, `pass_started_at` and
//! `last_sync_at` (the TTL) as they were and sets `last_full_at` when it
//! completes. A full pass stopped early stores its keyset cursor in
//! `full_cursor`, reports `partial`, and the next `sync --full` resumes from
//! it (an incremental `sync` keeps the cursor and does not resume it). It
//! takes the same per-repository lock as an incremental pass, and is
//! skipped when another process completed a full listing while it waited.
//!
//! # Details
//! [`GitHubIndexer::fetch_issue`] reads the issue, its last `gate_comments`
//! comments, and its timeline (for linked PRs) through conditional, cached
//! requests (`issue_detail_ttl`). [`IssueIndexer::issue_live`] reads the same
//! with `Gateway::get_live` for gates. Timeline `Link` pages must stay on
//! `https://api.github.com` and end in `/timeline` (dwave `safe_api_url`);
//! anything else is refused, since a gate cannot vouch for linked PRs it did not read.
//!
//! # Issues that left the repository
//! A transferred, deleted, or discussion-converted issue drops out of the
//! repository's listing, so no sync ever closes its row. A detail read is
//! where GitHub says so: a 404 or 410, a 301 (transfer; `HttpTransport` does
//! not follow redirects), or, through `gh`, which follows them, an issue
//! with another number (a transfer; a renamed repository keeps its numbers
//! and is not treated as gone). The row becomes a tombstone
//! ([`crate::store::issues::GONE_STATE`]) unless it was fetched after that
//! answer, and leaves `candidates`; the read fails with
//! [`ScoutError::NotFound`] naming the reason, as a 404 always did. A
//! network detail read showing the number is a pull request tombstones the
//! row too (the detail is still returned). Issue marks and their history are
//! untouched. Transient failures (5xx, rate limits, network) change nothing.
//! A tombstone is kept rather than deleted so a listing page fetched before
//! it cannot resurrect the issue; GitHub listing it again later does.

use crate::config::Config;
use crate::error::{Result, ScoutError};
use crate::freshness::{Freshness, Live, LiveRead, Origin};
use crate::gateway::Gateway;
use crate::models::{
    IssueComment, IssueDetail, IssueRef, IssueRow, IssueState, LinkedPr, RepoName,
};
use crate::store::issues::GONE_STATE;
use crate::store::{ScopeLock, SharedStore, Store, SyncState};
use crate::transport::{ApiRequest, ApiResponse};
use anyhow::{anyhow, bail, Context};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Why a sync sent no requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncSkip {
    /// `--offline`.
    Offline,
    /// The last complete pass is younger than `issue_index_ttl`.
    Fresh,
    /// Another process held the repository's sync lock past `lock_wait`
    /// (or an older binary held the lock file it shares with other scopes;
    /// see `Store::lock_scope`).
    Locked,
}

/// The most `new_refs` one [`SyncReport`] lists.
pub const NEW_REFS_CAP: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub repo: RepoName,
    /// Issues written because they are new or their index fields changed.
    pub updated: u32,
    /// Issues seen for the first time — with `updated`, drives exit code 10.
    pub new_issues: u32,
    /// The refs counted in `new_issues`, in listing order, at most
    /// [`NEW_REFS_CAP`]; `new_refs_truncated` is set when more were seen.
    #[serde(default)]
    pub new_refs: Vec<IssueRef>,
    #[serde(default)]
    pub new_refs_truncated: bool,
    /// Issues listed again with nothing new (overlap window).
    #[serde(default)]
    pub unchanged: u32,
    /// Pull requests in the listing, not indexed.
    #[serde(default)]
    pub skipped_prs: u32,
    /// The `since` sent (watermark minus overlap); `None` on the first pass.
    pub since: Option<DateTime<Utc>>,
    /// Budget, quota, or network stopped the sync early; the watermark only
    /// covers what was stored, and the next run resumes from it.
    pub partial: bool,
    /// The first pass (`state=open`, no `since`) rather than an incremental one.
    #[serde(default)]
    pub first_pass: bool,
    /// `sync --full`. On a repository whose first pass completed this is a
    /// re-listing of open issues: `since` above is its resume cursor (`None`
    /// from the start), and `watermark` is the incremental one, which it
    /// leaves unchanged. Otherwise it is the first pass (`first_pass`).
    #[serde(default)]
    pub full: bool,
    /// Rows indexed before their body was ([`crate::store::issues::body_indexed`]
    /// false) that this pass rewrote with it.
    #[serde(default)]
    pub bodies_indexed: u32,
    #[serde(default)]
    pub pages: u32,
    /// Network requests sent for this repository.
    #[serde(default)]
    pub requests: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SyncSkip>,
    /// Watermark after this run.
    #[serde(default)]
    pub watermark: Option<DateTime<Utc>>,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Set with `partial` when the request budget, the quota reserve or the
    /// shared window stopped the sync ([`is_request_limit`]); internal, so
    /// `discover` can stop its run too. Not serialized.
    #[serde(skip)]
    pub limit_reached: bool,
}

/// Request-limit errors: the budget, the quota reserve, the shared window.
/// Every later request of the invocation would fail the same way.
pub fn is_request_limit(error: &anyhow::Error) -> bool {
    matches!(
        ScoutError::find(error),
        Some(
            ScoutError::BudgetExhausted { .. }
                | ScoutError::QuotaReserved { .. }
                | ScoutError::WindowLimit { .. }
        )
    )
}

impl SyncReport {
    /// An empty report for `repo` (no requests, no changes).
    pub fn new(repo: &RepoName) -> Self {
        Self {
            repo: repo.clone(),
            updated: 0,
            new_issues: 0,
            new_refs: Vec::new(),
            new_refs_truncated: false,
            unchanged: 0,
            skipped_prs: 0,
            since: None,
            partial: false,
            first_pass: false,
            full: false,
            bodies_indexed: 0,
            pages: 0,
            requests: 0,
            skipped: None,
            watermark: None,
            warnings: Vec::new(),
            limit_reached: false,
        }
    }

    /// Whether new or changed issues were indexed (§10 exit code 10).
    pub fn has_changes(&self) -> bool {
        self.updated > 0
    }

    /// The index may be stale: the sync stopped early, or was skipped because
    /// another agent was syncing the repository. Callers set `meta.partial`.
    pub fn stale(&self) -> bool {
        self.partial || self.skipped == Some(SyncSkip::Locked)
    }
}

pub trait IssueIndexer {
    /// Refreshes one repository's index according to `mode` (TTL 1h by default).
    fn sync(&self, repo: &RepoName, mode: Freshness) -> Result<SyncReport>;

    /// Issue with body, recent comments, and timeline PRs (TTL 30m, `issue show`).
    fn issue(&self, issue: &IssueRef, mode: Freshness) -> Result<IssueDetail>;

    /// Gate variant: always live (§8). Fails with [`ScoutError::NotFound`]
    /// when the answer is the same issue in another repository (renamed, or
    /// moved to another owner): a gate must not decide under the old name.
    fn issue_live(&self, issue: &IssueRef, live: LiveRead) -> Result<Live<IssueDetail>>;
}

/// An issue detail read in a cached mode, with what the envelope needs.
#[derive(Clone, Debug, PartialEq)]
pub struct IssueFetch {
    pub detail: IssueDetail,
    /// Oldest confirmation time among the responses used.
    pub as_of: DateTime<Utc>,
    /// Stale-cache notes; non-empty means `meta.partial`.
    pub warnings: Vec<String>,
}

pub struct GitHubIndexer {
    pub gateway: Arc<Gateway>,
    pub store: SharedStore,
    pub config: Config,
}

#[derive(Clone, Copy)]
enum Read {
    Cached(Freshness),
    Live(LiveRead),
}

struct Page {
    response: ApiResponse,
    fetched_at: DateTime<Utc>,
    origin: Origin,
}

struct DetailRead {
    detail: IssueDetail,
    as_of: DateTime<Utc>,
    all_not_modified: bool,
    warnings: Vec<String>,
}

/// GitHub timestamps (`2026-11-25T10:00:00Z`).
fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    value
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

fn github_time(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Index fields of one issue from GitHub's REST JSON.
pub fn parse_issue_row(
    repo: &RepoName,
    value: &Value,
    fetched_at: DateTime<Utc>,
) -> Result<IssueRow> {
    let number = value["number"]
        .as_u64()
        .ok_or_else(|| anyhow!("issue in {repo} without a number"))?;
    let updated_at = parse_time(&value["updated_at"])
        .ok_or_else(|| anyhow!("issue {repo}#{number} without updated_at"))?;
    let strings = |key: &str, field: &str| -> Vec<String> {
        value[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item[field].as_str().or_else(|| item.as_str()))
            .map(str::to_owned)
            .collect()
    };
    let mut assignees: BTreeSet<String> = strings("assignees", "login").into_iter().collect();
    if let Some(login) = value["assignee"]["login"].as_str() {
        assignees.insert(login.to_owned());
    }
    Ok(IssueRow {
        issue: IssueRef::new(repo.clone(), number),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        state: IssueState::from_stored(value["state"].as_str().unwrap_or("open")),
        labels: strings("labels", "name"),
        assignees: assignees.into_iter().collect(),
        comments: value["comments"]
            .as_u64()
            .and_then(|c| u32::try_from(c).ok())
            .unwrap_or(0),
        created_at: parse_time(&value["created_at"]),
        updated_at,
        fetched_at,
    })
}

/// The `rel="next"` target of a `Link` header (dwave `next_link`).
pub fn next_link(header: &str) -> Option<&str> {
    header.split(',').find_map(|part| {
        let (url, parameters) = part.trim().strip_prefix('<')?.split_once('>')?;
        parameters
            .split(';')
            .any(|parameter| {
                parameter
                    .trim()
                    .split_once('=')
                    .is_some_and(|(key, value)| {
                        key.trim() == "rel"
                            && value
                                .trim()
                                .trim_matches('"')
                                .split_whitespace()
                                .any(|rel| rel == "next")
                    })
            })
            .then_some(url)
    })
}

/// A pagination link we are willing to follow: plain `https://api.github.com`,
/// no credentials, port, or fragment, and a path ending in `suffix`.
pub fn safe_api_url(url: &str, suffix: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.github.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.path().ends_with(suffix)
    })
}

/// Timeline `cross-referenced` / `connected` events add a PR, `disconnected`
/// removes it (adapted from dwave `apply_pr_event`), but only while the PR is
/// linked through the Development sidebar alone: `disconnected` undoes a
/// `connected` link, never a cross-reference (a mention in a PR body or
/// commit stays), so once a PR has cross-referenced the issue its `event`
/// stays `cross-referenced` in any order of events. Later events fill in an
/// author or state but never erase one.
///
/// Two shapes occur. `cross-referenced` carries the PR as an issue object in
/// `source.issue` (with a `pull_request` key, `html_url`, `user`). Real
/// `connected` / `disconnected` events (Development sidebar links) carry a
/// bare `subject` instead: `{type: "pull_request", number, url (API),
/// state, merged_at, repository: {full_name, ...}}`, no `user`, no
/// `html_url`. Sidebar links can also be absent from the timeline entirely,
/// which is why gates add the GraphQL closing references
/// (`closedByPullRequestsReferences`) on top.
pub fn apply_pr_event(event: &Value, prs: &mut BTreeMap<String, LinkedPr>) {
    let Some(found) = event_pr(event) else {
        return;
    };
    match event["event"].as_str() {
        Some(name @ ("cross-referenced" | "connected")) => {
            let pr = prs.entry(found.url.clone()).or_insert_with(|| LinkedPr {
                url: found.url,
                event: name.to_owned(),
                author: None,
                state: None,
                head_ref: None,
            });
            if name == "cross-referenced" {
                pr.event = name.to_owned();
            }
            if found.author.is_some() {
                pr.author = found.author;
            }
            if found.state.is_some() {
                pr.state = found.state;
            }
        }
        Some("disconnected")
            if prs
                .get(&found.url)
                .is_some_and(|pr| pr.event == "connected") =>
        {
            prs.remove(&found.url);
        }
        _ => {}
    }
}

struct EventPr {
    url: String,
    author: Option<String>,
    state: Option<String>,
}

fn event_pr(event: &Value) -> Option<EventPr> {
    let source = &event["source"]["issue"];
    let target = &event["subject"];
    let as_issue = [source, target].into_iter().find_map(|issue| {
        let pr = issue.get("pull_request")?.as_object()?;
        let url = pr
            .get("html_url")
            .and_then(Value::as_str)
            .or_else(|| issue["html_url"].as_str())?;
        let merged = pr.get("merged_at").is_some_and(|m| !m.is_null());
        Some(EventPr {
            url: url.to_owned(),
            author: issue["user"]["login"].as_str().map(str::to_owned),
            state: if merged {
                Some("merged".into())
            } else {
                issue["state"].as_str().map(str::to_owned)
            },
        })
    });
    as_issue.or_else(|| {
        // The bare `subject` of `connected` / `disconnected`.
        if target["type"].as_str() != Some("pull_request") {
            return None;
        }
        let number = target["number"].as_u64()?;
        let repo = target["repository"]["full_name"].as_str()?;
        let merged = target.get("merged_at").is_some_and(|m| !m.is_null());
        Some(EventPr {
            url: format!("https://github.com/{repo}/pull/{number}"),
            author: None,
            state: if merged {
                Some("merged".into())
            } else {
                target["state"].as_str().map(str::to_ascii_lowercase)
            },
        })
    })
}

/// Errors after which a sync keeps what it stored and reports `partial`.
fn resumable(error: &anyhow::Error) -> bool {
    match ScoutError::find(error) {
        Some(
            ScoutError::BudgetExhausted { .. }
            | ScoutError::QuotaReserved { .. }
            | ScoutError::WindowLimit { .. }
            | ScoutError::NetworkUnavailable { .. },
        ) => true,
        Some(ScoutError::HttpStatus { status, .. }) => {
            matches!(status, 403 | 429) || *status >= 500
        }
        _ => false,
    }
}

impl GitHubIndexer {
    pub fn new(gateway: Arc<Gateway>, store: SharedStore, config: Config) -> Self {
        Self {
            gateway,
            store,
            config,
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// [`Store::lock_scope`], polled so the store mutex is only held for each
    /// attempt, not while another process keeps the lock.
    fn lock_scope(&self, scope: &str, max_wait: Duration) -> Result<Option<ScopeLock>> {
        let start = Instant::now();
        loop {
            let lock = self.store().lock_scope(scope, Duration::ZERO)?;
            let elapsed = start.elapsed();
            if lock.is_some() || elapsed >= max_wait {
                return Ok(lock);
            }
            thread::sleep(Duration::from_millis(25).min(max_wait - elapsed));
        }
    }

    fn within_ttl(state: &SyncState, now: DateTime<Utc>, ttl: Duration) -> bool {
        !state.partial
            && state
                .last_sync_at
                .is_some_and(|at| (now - at).to_std().is_ok_and(|age| age < ttl))
    }

    /// `sync --full`: re-lists every open issue of `repo` and rewrites its
    /// rows, ignoring the TTL, without moving the incremental watermark
    /// (module docs, "Full re-listing").
    pub fn sync_full(&self, repo: &RepoName) -> Result<SyncReport> {
        self.sync_repo(repo, Freshness::Fresh, true)
    }

    fn sync_repo(&self, repo: &RepoName, mode: Freshness, full: bool) -> Result<SyncReport> {
        let ttls = self.config.ttls();
        let mut report = SyncReport::new(repo);
        report.full = full;
        let started = Utc::now();
        let state = self.store().sync_state(repo)?;
        let full_before = state.last_full_at;
        report.watermark = state.since;
        if !mode.allows_fetch() {
            report.skipped = Some(SyncSkip::Offline);
            return Ok(report);
        }
        if mode == Freshness::Default && Self::within_ttl(&state, started, ttls.issue_index) {
            report.skipped = Some(SyncSkip::Fresh);
            return Ok(report);
        }

        // One syncer per repository across processes. The guard owns a file
        // handle, not the store mutex, so the gateway can still use the store.
        let scope = format!("sync {}", repo.key());
        let guard = self.lock_scope(&scope, self.config.lock_wait())?;
        let Some(_guard) = guard else {
            report.skipped = Some(SyncSkip::Locked);
            report
                .warnings
                .push(format!("another agent is syncing {repo}; skipped"));
            return Ok(report);
        };
        // Another process may have finished a pass while we waited.
        let state = self.store().sync_state(repo)?;
        if mode == Freshness::Default && Self::within_ttl(&state, Utc::now(), ttls.issue_index) {
            report.skipped = Some(SyncSkip::Fresh);
            report.watermark = state.since;
            return Ok(report);
        }
        // ... or a complete listing of open issues, which is what a full pass
        // would do again.
        if full && state.last_full_at != full_before && state.full_cursor.is_none() {
            report.skipped = Some(SyncSkip::Fresh);
            report.watermark = state.since;
            report.warnings.push(format!(
                "another agent completed a full listing of {repo} while this one waited; skipped"
            ));
            return Ok(report);
        }

        let first_pass = state.last_full_at.is_none();
        // A full re-listing beside the incremental pass; on a repository
        // whose first pass never completed, `--full` is that first pass.
        let full_pass = full && !first_pass;
        // An overlap reaching before 1970 (or out of chrono's range) lists
        // from the epoch: nothing on GitHub is older, and it formats as a
        // valid `since`.
        let since = state.since.map(|since| {
            chrono::TimeDelta::from_std(ttls.index_overlap)
                .ok()
                .and_then(|overlap| since.checked_sub_signed(overlap))
                .map_or(DateTime::UNIX_EPOCH, |since| {
                    since.max(DateTime::UNIX_EPOCH)
                })
        });
        // A full pass starts from its own resume cursor, not the watermark.
        let since = if full_pass { state.full_cursor } else { since };
        report.first_pass = first_pass;
        report.since = since;
        let pass_started = state
            .pass_started_at
            .filter(|_| state.partial)
            .unwrap_or(started);
        let base = format!(
            "/repos/{}/{}/issues?state={}&sort=updated&direction=asc&per_page=100",
            repo.owner(),
            repo.name(),
            if first_pass || full_pass {
                "open"
            } else {
                "all"
            }
        );
        let keyed = |since: Option<DateTime<Utc>>| match since {
            Some(since) => format!("{base}&since={}", github_time(since)),
            None => base.clone(),
        };

        let requests_before = self.gateway.metrics().requests;
        // Where this pass resumes: the incremental watermark, or a full
        // pass's own cursor. `watermark` is the newest `updated_at` stored.
        let resume_from = if full_pass {
            state.full_cursor
        } else {
            state.since
        };
        let mut watermark = resume_from;
        // Set once a page made no progress and its `Link` page was followed:
        // page numbers can skip items, so the watermark stays at the pass's
        // starting one (or the `since` of that request when there was none)
        // unless the pass completes without seeing an item move.
        let mut capped: Option<Option<DateTime<Utc>>> = None;
        // An item stored by this pass came back with a newer `updated_at`:
        // the listing shifted, so `Link` pages may have skipped an item.
        let mut moved = false;
        let mut cursor = since;
        // Issue number -> `updated_at` already stored by this pass.
        let mut seen: BTreeMap<u64, DateTime<Utc>> = BTreeMap::new();
        let mut visited = BTreeSet::new();
        let mut next = Some(keyed(cursor));
        let mut complete = false;
        while let Some(url) = next.take() {
            if url.starts_with("https://") && !safe_api_url(&url, "/issues") {
                report.partial = true;
                report
                    .warnings
                    .push(format!("refused a pagination link outside the API: {url}"));
                break;
            }
            if !visited.insert(url.clone()) {
                report.partial = true;
                report
                    .warnings
                    .push(format!("pagination loop at {url}; stopped"));
                break;
            }
            let response = match self.gateway.send(&ApiRequest::get(url.as_str())) {
                Ok(response) => response,
                Err(error) if resumable(&error) => {
                    report.partial = true;
                    report.limit_reached = is_request_limit(&error);
                    report
                        .warnings
                        .push(format!("sync of {repo} stopped early: {error:#}"));
                    break;
                }
                Err(error) => return Err(error),
            };
            if response.status == 404 {
                return Err(ScoutError::NotFound {
                    what: format!("repository {repo}"),
                }
                .into());
            }
            let items: Vec<Value> = response
                .json_body()
                .with_context(|| format!("issue listing of {repo}"))?;
            let fetched_at = Utc::now();
            let mut rows = Vec::new();
            let mut page_max: Option<DateTime<Utc>> = None;
            for item in &items {
                let updated = parse_time(&item["updated_at"]);
                if let Some(updated) = updated {
                    page_max = Some(page_max.map_or(updated, |m| m.max(updated)));
                }
                // `since` is inclusive: skip what this pass already stored.
                if let (Some(number), Some(updated)) = (item["number"].as_u64(), updated) {
                    match seen.insert(number, updated) {
                        Some(before) if before == updated => continue,
                        Some(_) => moved = true,
                        None => {}
                    }
                }
                if item.get("pull_request").is_some() {
                    report.skipped_prs += 1;
                    continue;
                }
                rows.push((parse_issue_row(repo, item, fetched_at)?, item.clone()));
            }
            if let Some(max) = page_max {
                watermark = Some(watermark.map_or(max, |w| w.max(max)));
            }
            report.pages += 1;
            next = match response.header_value("link").and_then(next_link) {
                None => None,
                Some(link) => match page_max {
                    // Progress: restart at page 1 from the newest time seen.
                    Some(max) if cursor.is_none_or(|c| max > c) => {
                        cursor = Some(max);
                        // A full pass past a cluster checkpoints from here
                        // on: a run cut short inside the cluster resumes at
                        // it (the pin below), but one cut short later must
                        // not restart there, or a remainder longer than one
                        // budget never completes. Resuming here skips at
                        // most what this run's own page-numbered pages
                        // skipped, which a completed run skips too.
                        if full_pass {
                            capped = None;
                        }
                        Some(keyed(cursor))
                    }
                    // A full page at one timestamp: only page numbers move on.
                    // A full pass pins to the `since` of this request: every
                    // item before it is stored. It needs no older pin, since
                    // its cursor is not a watermark.
                    _ => {
                        capped.get_or_insert(if full_pass {
                            cursor
                        } else {
                            resume_from.or(cursor)
                        });
                        Some(link.to_owned())
                    }
                },
            };
            let checkpoint = if full_pass {
                SyncState {
                    full_cursor: capped.unwrap_or(watermark),
                    ..state.clone()
                }
            } else {
                SyncState {
                    since: capped.unwrap_or(watermark),
                    last_full_at: state.last_full_at,
                    last_sync_at: state.last_sync_at,
                    partial: true,
                    pass_started_at: Some(pass_started),
                    full_cursor: state.full_cursor,
                }
            };
            let stats = {
                let mut store = self.store();
                let stats = store.save_issues(&rows)?;
                if next.is_some() {
                    store.save_sync_state(repo, &checkpoint)?;
                }
                stats
            };
            report.new_issues += stats.new;
            for issue in stats.new_refs {
                if report.new_refs.len() < NEW_REFS_CAP {
                    report.new_refs.push(issue);
                } else {
                    report.new_refs_truncated = true;
                }
            }
            report.updated += stats.new + stats.changed;
            report.unchanged += stats.unchanged;
            report.bodies_indexed += stats.bodies_indexed;
            if next.is_none() {
                complete = true;
            }
        }

        let final_state = if full_pass {
            // The incremental state is left as it was (module docs).
            if complete {
                SyncState {
                    last_full_at: Some(started),
                    full_cursor: None,
                    ..state
                }
            } else {
                report.partial = true;
                // Every early stop above warned why; add how to resume to
                // that one warning rather than a second line per repository.
                let resume = format!("run `contrib-scout sync --full {repo}` again to resume it");
                match report.warnings.last_mut() {
                    Some(why) => {
                        why.push_str("; ");
                        why.push_str(&resume);
                    }
                    None => report
                        .warnings
                        .push(format!("full listing of {repo} stopped early; {resume}")),
                }
                SyncState {
                    full_cursor: capped.unwrap_or(watermark),
                    ..state
                }
            }
        } else if complete {
            SyncState {
                // Complete, so every shift by an update was seen (module docs).
                since: match capped {
                    Some(pin) if first_pass || moved => pin,
                    _ => Some(pass_started),
                },
                last_full_at: if first_pass {
                    Some(started)
                } else {
                    state.last_full_at
                },
                last_sync_at: Some(started),
                partial: false,
                pass_started_at: None,
                // A completed first pass is a complete listing of open issues.
                full_cursor: if first_pass { None } else { state.full_cursor },
            }
        } else {
            report.partial = true;
            SyncState {
                since: capped.unwrap_or(watermark),
                last_full_at: state.last_full_at,
                last_sync_at: Some(started),
                partial: true,
                pass_started_at: Some(pass_started),
                full_cursor: state.full_cursor,
            }
        };
        self.store().save_sync_state(repo, &final_state)?;
        report.watermark = final_state.since;
        report.requests = self.gateway.metrics().requests - requests_before;
        Ok(report)
    }

    fn read(&self, path: &str, read: Read, ttl: Duration) -> Result<(Page, Option<String>)> {
        let request = ApiRequest::get(path);
        match read {
            Read::Cached(freshness) => {
                let fetched = self.gateway.get(&request, freshness, ttl)?;
                Ok((
                    Page {
                        response: fetched.response,
                        fetched_at: fetched.fetched_at,
                        origin: fetched.origin,
                    },
                    fetched.stale,
                ))
            }
            Read::Live(live) => {
                let live = self.gateway.get_live(&request, live)?;
                let origin = if live.not_modified() {
                    Origin::NotModified
                } else {
                    Origin::Network
                };
                let fetched_at = live.as_of();
                Ok((
                    Page {
                        response: live.into_inner(),
                        fetched_at,
                        origin,
                    },
                    None,
                ))
            }
        }
    }

    fn detail(&self, issue: &IssueRef, read: Read) -> Result<DetailRead> {
        let ttl = self.config.ttls().issue_detail;
        let base = format!(
            "/repos/{}/{}/issues/{}",
            issue.repo.owner(),
            issue.repo.name(),
            issue.number
        );
        let mut as_of: Option<DateTime<Utc>> = None;
        let mut all_not_modified = true;
        let mut warnings = Vec::new();
        let mut note = |page: &Page, stale: Option<String>, warnings: &mut Vec<String>| {
            as_of = Some(as_of.map_or(page.fetched_at, |t| t.min(page.fetched_at)));
            all_not_modified &= page.origin == Origin::NotModified;
            warnings.extend(stale);
        };

        let (page, stale) = match self.read(&base, read, ttl) {
            Ok(read) => read,
            // A definitive answer that the issue left the repository. Every
            // other failure (5xx, rate limit, network) is transient and
            // changes nothing.
            Err(error) => {
                let why = match ScoutError::find(&error) {
                    Some(ScoutError::HttpStatus { status: 410, .. }) => "HTTP 410: deleted",
                    Some(ScoutError::HttpStatus { status: 301, .. }) => {
                        "HTTP 301: transferred, or the repository was renamed"
                    }
                    _ => return Err(error),
                };
                return Err(self.gone(issue, why.to_owned(), Utc::now())?);
            }
        };
        note(&page, stale, &mut warnings);
        // Only an answer GitHub just gave refreshes the index.
        let confirmed = (page.origin != Origin::Cache).then_some(page.fetched_at);
        if page.response.status == 404 {
            // A cached 404 is still GitHub's answer as of its `fetched_at`
            // (it may predate this rule, or the row may have been indexed
            // after it); `mark_issue_gone` leaves rows fetched later alone.
            let why = "HTTP 404: deleted, transferred, or converted to a discussion";
            return Err(self.gone(issue, why.to_owned(), page.fetched_at)?);
        }
        let body: Value = page
            .response
            .json_body()
            .with_context(|| format!("issue {issue}"))?;
        if let Some(moved) = moved_to(issue, &body) {
            // `gh` follows the 301 of a transferred issue to its new home.
            let why = format!("now {moved}: transferred");
            return Err(self.gone(issue, why, page.fetched_at)?);
        }
        // The same number in another repository: renamed or moved to another
        // owner. Kept for the index and `issue show` (see `moved_to`), but a
        // live (gate) read must not decide under the old name. Fail closed:
        // every repository the answer names must be this one (either URL may
        // be the stale one), and it must name at least one.
        if let Read::Live(_) = read {
            let named: Vec<String> = [api_repo(&body), html_repo(&body)]
                .into_iter()
                .flatten()
                .collect();
            if named.is_empty() {
                bail!(
                    "GitHub's answer for issue {issue} names no repository (no usable repository_url or html_url), so it cannot be confirmed as an issue of {}",
                    issue.repo
                );
            }
            if let Some(repo) = named
                .iter()
                .find(|repo| !repo.eq_ignore_ascii_case(&issue.repo.to_string()))
            {
                let now = format!("{repo}#{}", issue.number);
                return Err(anyhow::Error::new(ScoutError::NotFound {
                    what: format!("issue {issue}"),
                })
                .context(format!(
                    "issue {issue} is now {now}: its repository moved or was renamed; re-run the gate on {now}"
                )));
            }
        }
        let row = parse_issue_row(&issue.repo, &body, page.fetched_at)?;
        if let Some(at) = confirmed {
            let mut store = self.store();
            if body.get("pull_request").is_none() {
                // Keep the index current; `save_issues` ignores older copies.
                store.save_issues(&[(row.clone(), body.clone())])?;
            } else {
                // The number is a pull request: never an open issue candidate.
                store.mark_issue_gone(issue, at)?;
            }
        }

        // The last `gate_comments` comments: at most the last two pages of size N.
        let wanted = self.config.gate_comments.min(100);
        let mut comments = Vec::new();
        if wanted > 0 && row.comments > 0 {
            let last_page = row.comments.div_ceil(wanted);
            let pages: Vec<u32> = if row.comments % wanted != 0 && last_page > 1 {
                vec![last_page - 1, last_page]
            } else {
                vec![last_page]
            };
            for number in pages {
                let path = format!("{base}/comments?per_page={wanted}&page={number}");
                let (page, stale) = self.read(&path, read, ttl)?;
                note(&page, stale, &mut warnings);
                if page.response.status == 404 {
                    continue;
                }
                let items: Vec<Value> = page
                    .response
                    .json_body()
                    .with_context(|| format!("comments of {issue}"))?;
                comments.extend(items.iter().filter_map(parse_comment));
            }
            let excess = comments.len().saturating_sub(wanted as usize);
            comments.drain(..excess);
        }

        let mut linked = BTreeMap::new();
        let mut next = Some(format!("{base}/timeline?per_page=100"));
        let mut visited = BTreeSet::new();
        while let Some(url) = next.take() {
            if url.starts_with("https://") && !safe_api_url(&url, "/timeline") {
                bail!("refusing a timeline pagination link outside https://api.github.com: {url}");
            }
            if !visited.insert(url.clone()) {
                bail!("timeline pagination loop for {issue} at {url}");
            }
            let (page, stale) = self.read(&url, read, ttl)?;
            note(&page, stale, &mut warnings);
            if page.response.status == 404 {
                return Err(ScoutError::NotFound {
                    what: format!("timeline of {issue}"),
                }
                .into());
            }
            let events: Vec<Value> = page
                .response
                .json_body()
                .with_context(|| format!("timeline of {issue}"))?;
            for event in &events {
                apply_pr_event(event, &mut linked);
            }
            next = page
                .response
                .header_value("link")
                .and_then(next_link)
                .map(str::to_owned);
        }

        Ok(DetailRead {
            detail: IssueDetail {
                author: body["user"]["login"].as_str().map(str::to_owned),
                body: body["body"].as_str().map(str::to_owned),
                comments,
                linked_prs: linked.into_values().collect(),
                is_pull_request: body.get("pull_request").is_some(),
                row,
            },
            as_of: as_of.unwrap_or_else(Utc::now),
            all_not_modified,
            warnings,
        })
    }

    /// The error for an issue GitHub says is no longer in its repository
    /// (`why` names the evidence). The indexed row becomes a tombstone
    /// unless it was fetched after `confirmed` (when GitHub gave that
    /// answer), which takes it out of `candidates`; issue marks and their
    /// history are kept. The error is
    /// [`ScoutError::NotFound`], as a plain 404 always was, so exit codes and
    /// the gates' fail-closed handling are unchanged.
    fn gone(
        &self,
        issue: &IssueRef,
        why: String,
        confirmed: DateTime<Utc>,
    ) -> Result<anyhow::Error> {
        let removed = {
            let mut store = self.store();
            store.mark_issue_gone(issue, confirmed)?;
            store
                .issue(issue)?
                .is_some_and(|row| row.data.state.as_str() == GONE_STATE)
        };
        // Without a tombstone the issue was never indexed, or was indexed
        // after this answer; do not claim it left.
        let message = if removed {
            format!(
                "issue {issue} no longer exists in {} ({why}); it is no longer offered as a candidate",
                issue.repo
            )
        } else {
            format!("issue {issue} was not found in {} ({why})", issue.repo)
        };
        Ok(anyhow::Error::new(ScoutError::NotFound {
            what: format!("issue {issue}"),
        })
        .context(message))
    }

    /// [`IssueIndexer::issue`] with the stale-cache warnings and `as_of` the
    /// envelope needs. Also refreshes the issue's index row when the read
    /// reached the network.
    pub fn fetch_issue(&self, issue: &IssueRef, mode: Freshness) -> Result<IssueFetch> {
        let read = match mode.live() {
            Some(live) => Read::Live(live),
            None => Read::Cached(mode),
        };
        let read = self.detail(issue, read)?;
        Ok(IssueFetch {
            detail: read.detail,
            as_of: read.as_of,
            warnings: read.warnings,
        })
    }
}

/// `owner/repo#N` of the issue in `body` when GitHub answered a request for
/// `issue` with another issue: a followed transfer redirect. A transfer gives
/// the issue the destination's next number, so only a different `number`
/// counts. The same number under another repository name is a renamed
/// repository, whose listing `gh` also follows; tombstoning it would flip
/// the row between gone and open on every sync.
fn moved_to(issue: &IssueRef, body: &Value) -> Option<String> {
    let number = body["number"].as_u64()?;
    if number == issue.number {
        return None;
    }
    let repo = answered_repo(body).unwrap_or_else(|| issue.repo.to_string());
    Some(format!("{repo}#{number}"))
}

/// `owner/repo` of the issue in `body`: its `repository_url`, else its `html_url`.
fn answered_repo(body: &Value) -> Option<String> {
    api_repo(body).or_else(|| html_repo(body))
}

/// `owner/repo` from the issue's `repository_url` (`…/repos/{owner}/{repo}`).
fn api_repo(body: &Value) -> Option<String> {
    body["repository_url"]
        .as_str()
        .and_then(|url| url.split_once("/repos/"))
        .map(|(_, repo)| repo.trim_end_matches('/').to_owned())
}

/// `owner/repo` from the issue's `html_url` (`https://{host}/{owner}/{repo}/…`).
fn html_repo(body: &Value) -> Option<String> {
    let path = body["html_url"].as_str()?.split_once("://")?.1;
    let mut parts = path.split('/').skip(1);
    Some(format!("{}/{}", parts.next()?, parts.next()?))
}

fn parse_comment(value: &Value) -> Option<IssueComment> {
    Some(IssueComment {
        author: value["user"]["login"].as_str().map(str::to_owned),
        author_association: value["author_association"].as_str().map(str::to_owned),
        body: value["body"].as_str().unwrap_or_default().to_owned(),
        created_at: parse_time(&value["created_at"])?,
        url: value["html_url"].as_str().unwrap_or_default().to_owned(),
        body_truncated: false,
        body_chars: None,
    })
}

impl IssueIndexer for GitHubIndexer {
    fn sync(&self, repo: &RepoName, mode: Freshness) -> Result<SyncReport> {
        self.sync_repo(repo, mode, false)
    }

    fn issue(&self, issue: &IssueRef, mode: Freshness) -> Result<IssueDetail> {
        Ok(self.fetch_issue(issue, mode)?.detail)
    }

    fn issue_live(&self, issue: &IssueRef, live: LiveRead) -> Result<Live<IssueDetail>> {
        let read = self.detail(issue, Read::Live(live))?;
        Ok(Live::new(read.detail, read.as_of, read.all_not_modified))
    }
}
