//! `sync`: incremental issue index refresh (§7, §9, §10). Step 5 owns this file.
//! The request cap is the global `--max-requests`, shared by every repository
//! in one invocation. Exit code 10 when any new or changed issue was indexed.
//!
//! After the issue pass of every repository, `sync` also refreshes each
//! repository's stored *metadata* profile (`GET /repos/{owner}/{repo}`, one
//! conditional request, `repo_ttl` 7d) with `Default` freshness, so candidates
//! of tracked repositories get the repository half of their score and a
//! language for `candidates --lang`. Activity metrics (GraphQL, the most
//! expensive data) are deliberately not computed here: §7 reserves them for
//! repositories that passed the policy check (`discover`, `repo show`).
//! Profiles run last so they never starve the issue index of budget; a
//! profile failure is reported per repository and never fails the sync.
//!
//! `--full` re-lists every open issue instead (`GitHubIndexer::sync_full`),
//! which fills the body excerpts of rows indexed before excerpts existed and
//! never moves the incremental watermark. With `--all-tracked` it serves
//! repositories never listed in full first, then unfinished full passes,
//! then the oldest `last_full_at` (`data.order: "oldest_full_first"`).

use super::Context;
use crate::render::{Exit, Report};
use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::Args;
use contrib_scout_core::config::Config;
use contrib_scout_core::gateway::Gateway;
use contrib_scout_core::index::{GitHubIndexer, IssueIndexer, SyncReport};
use contrib_scout_core::models::Stance;
use contrib_scout_core::policy::reminder_for;
use contrib_scout_core::profile::{GitHubProfiler, RepoProfiler};
use contrib_scout_core::store::tracked::TrackedStatus;
use contrib_scout_core::store::{SharedStore, Store, SyncState};
use contrib_scout_core::{Freshness, RepoName, ScoutError};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

#[derive(Args, Debug)]
#[command(
    after_help = "Each synced repository's metadata profile is refreshed too, after all issue passes: one extra request (GET /repos/{owner}/{repo}) on a repository's first sync and once per repo_ttl (default 7d) after that, zero within it. Activity metrics are not computed by sync. --offline skips it; --fresh does not apply to it."
)]
pub struct SyncArgs {
    /// Sync every tracked repository (for the scheduled task).
    #[arg(long, conflicts_with = "repos")]
    pub all_tracked: bool,
    /// Repositories to sync (owner/repo); required unless --all-tracked.
    #[arg(value_name = "OWNER/REPO")]
    pub repos: Vec<RepoName>,
    /// Re-list every open issue, ignoring the TTL, to index the bodies of
    /// rows stored without one; about 1 request per 100 open issues and PRs.
    /// Never moves the incremental watermark; a pass cut short resumes on
    /// the next `sync --full`. Not with --offline.
    #[arg(long)]
    pub full: bool,
}

/// What happened to a repository's metadata profile during `sync`
/// (`data.repos[].profile`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProfileRefresh {
    pub status: ProfileStatus,
    /// Requests sent for the profile (0 when answered from the cache).
    pub requests: u32,
    /// Why it was skipped: `offline`, `policy_bans`, or `budget_exhausted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The failure, when `status` is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileStatus {
    /// Stored profile younger than `repo_ttl`; no request.
    Cached,
    /// Requested (200 stored, or 304 confirmed).
    Fetched,
    /// The refresh failed (budget, quota, network, 403/429/5xx) and the
    /// older stored copy was kept; `error` carries the gateway's note.
    Stale,
    Skipped,
    Failed,
}

impl ProfileRefresh {
    fn skipped(reason: &str) -> Self {
        Self {
            status: ProfileStatus::Skipped,
            requests: 0,
            reason: Some(reason.into()),
            error: None,
        }
    }
}

/// The outcome of syncing a list of repositories.
pub(crate) struct SyncRun {
    pub reports: Vec<SyncReport>,
    /// One per entry of `reports`.
    pub profiles: Vec<ProfileRefresh>,
    pub failures: Vec<Value>,
    pub first_error: Option<anyhow::Error>,
    /// Profile warnings (failures, stale fallbacks); each one makes the run partial.
    pub profile_warnings: Vec<String>,
}

impl SyncRun {
    /// `data.repos`: each [`SyncReport`] with its additive `profile` field.
    pub fn repos_json(&self) -> Result<Vec<Value>> {
        self.reports
            .iter()
            .zip(&self.profiles)
            .map(|(report, profile)| {
                let mut value = serde_json::to_value(report)?;
                if let Value::Object(map) = &mut value {
                    map.insert("profile".into(), serde_json::to_value(profile)?);
                }
                Ok(value)
            })
            .collect()
    }
}

/// Syncs the issue index of `repos`, then refreshes their metadata profiles.
pub(crate) fn sync_repos(
    gateway: &Arc<Gateway>,
    store: &SharedStore,
    config: &Config,
    repos: &[RepoName],
    freshness: Freshness,
    full: bool,
) -> Result<SyncRun> {
    let indexer = GitHubIndexer::new(gateway.clone(), store.clone(), config.clone());
    let mut run = SyncRun {
        reports: Vec::new(),
        profiles: Vec::new(),
        failures: Vec::new(),
        first_error: None,
        profile_warnings: Vec::new(),
    };
    for repo in repos {
        let result = if full {
            indexer.sync_full(repo)
        } else {
            indexer.sync(repo, freshness)
        };
        match result {
            Ok(report) => run.reports.push(report),
            Err(error) => {
                run.failures.push(json!({
                    "repo": repo,
                    "error": format!("{error:#}"),
                }));
                run.first_error.get_or_insert(error);
            }
        }
    }

    let profiler = GitHubProfiler::new(gateway.clone(), store.clone(), config.clone());
    for report in &run.reports {
        let refresh = refresh_profile(
            &profiler,
            gateway,
            store,
            &report.repo,
            freshness,
            &mut run.profile_warnings,
        )?;
        match (&refresh.status, refresh.reason.as_deref()) {
            (ProfileStatus::Failed, _) => run.profile_warnings.push(format!(
                "repository metadata for {} unavailable: {}",
                report.repo,
                refresh.error.as_deref().unwrap_or_default()
            )),
            (ProfileStatus::Skipped, Some("budget_exhausted")) => {
                run.profile_warnings.push(format!(
                    "repository metadata for {} not refreshed: request budget exhausted",
                    report.repo
                ));
            }
            _ => {}
        }
        run.profiles.push(refresh);
    }
    Ok(run)
}

/// One repository's metadata profile with `Default` freshness: the stored
/// profile within `repo_ttl` (zero requests), else one conditional request.
/// Errors other than local store failures are captured, not returned.
fn refresh_profile(
    profiler: &GitHubProfiler,
    gateway: &Gateway,
    store: &SharedStore,
    repo: &RepoName,
    freshness: Freshness,
    warnings: &mut Vec<String>,
) -> Result<ProfileRefresh> {
    if !freshness.allows_fetch() {
        return Ok(ProfileRefresh::skipped("offline"));
    }
    let mark = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .effective_mark(repo)?;
    // Banned repositories are never candidates; do not spend on them (§7).
    if mark.is_some_and(|mark| mark.stance == Stance::Bans) {
        return Ok(ProfileRefresh::skipped("policy_bans"));
    }
    let before = gateway.metrics().requests;
    let result = profiler.profile(repo, Freshness::Default);
    let requests = gateway.metrics().requests.saturating_sub(before);
    // Served-stale notes: the refresh failed and the old stored copy was used.
    let stale = profiler.take_warnings();
    Ok(match result {
        Ok(_) if !stale.is_empty() => {
            warnings.extend(stale.iter().cloned());
            ProfileRefresh {
                status: ProfileStatus::Stale,
                requests,
                reason: None,
                error: Some(stale.join("; ")),
            }
        }
        Ok(_) => ProfileRefresh {
            status: if requests == 0 {
                ProfileStatus::Cached
            } else {
                ProfileStatus::Fetched
            },
            requests,
            reason: None,
            error: None,
        },
        Err(error)
            if matches!(
                ScoutError::find(&error),
                Some(ScoutError::BudgetExhausted { .. })
            ) =>
        {
            ProfileRefresh {
                requests,
                ..ProfileRefresh::skipped("budget_exhausted")
            }
        }
        Err(error) => ProfileRefresh {
            status: ProfileStatus::Failed,
            requests,
            reason: None,
            error: Some(format!("{error:#}")),
        },
    })
}

/// The `--all-tracked` order (`data.order: "stalest_first"`), so one shared
/// `--max-requests` budget rotates through every tracked repository instead of
/// always starting at the same names: never synced first; then repositories
/// whose last pass did not finish, oldest unfinished pass first
/// (`pass_started_at`); then complete ones by `last_sync_at`, oldest first;
/// ties by name. No cursor is stored: the order comes from `sync_state` alone.
///
/// Each entry is a repository's status with its `pass_started_at`. Unfinished
/// passes are not ordered by `last_sync_at`: the indexer stamps it (and
/// `partial`) even on an attempt the spent budget refused, so the repositories
/// a run missed look newer than the ones it served, and all of them share
/// that run's second, which would hand the tie to the same early names every
/// time. `pass_started_at` is kept across refused attempts, so it remembers
/// how long a repository has been waiting. A pass too large for one budget
/// stays ahead of complete repositories until it finishes.
pub(crate) fn stalest_first(
    mut entries: Vec<(TrackedStatus, Option<DateTime<Utc>>)>,
) -> Vec<RepoName> {
    // Stable: `tracked_status` lists by name, so ties keep name order.
    entries.sort_by_key(|(status, pass_started_at)| match status.partial {
        None => (0, None),
        Some(true) => (1, pass_started_at.or(status.last_sync_at)),
        Some(false) => (2, status.last_sync_at),
    });
    entries
        .into_iter()
        .map(|(status, _)| status.tracked.repo)
        .collect()
}

/// The `--all-tracked --full` order (`data.order: "oldest_full_first"`): a
/// full pass leaves `last_sync_at` alone, so [`stalest_first`] would hand a
/// small budget the same names on every run. Instead: never listed in full
/// (no `last_full_at`: the full pass is their first pass) first, then
/// unfinished full passes (`full_cursor`), then by oldest `last_full_at`;
/// ties by name. Each entry is a repository with its stored sync state.
pub(crate) fn oldest_full_first(mut entries: Vec<(RepoName, SyncState)>) -> Vec<RepoName> {
    // Stable: `tracked_status` lists by name, so ties keep name order.
    entries.sort_by_key(|(_, state)| match (state.last_full_at, state.full_cursor) {
        (None, _) => (0, None),
        (Some(at), Some(_)) => (1, Some(at)),
        (Some(at), None) => (2, Some(at)),
    });
    entries.into_iter().map(|(repo, _)| repo).collect()
}

/// Every tracked repository in [`oldest_full_first`] order. Local only.
pub(crate) fn tracked_full_order(
    store: &Store,
    now: DateTime<Utc>,
    ttl: Duration,
) -> Result<Vec<RepoName>> {
    let entries = store
        .tracked_status(now, ttl)?
        .into_iter()
        .map(|status| {
            let state = store.sync_state(&status.tracked.repo)?;
            Ok((status.tracked.repo, state))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(oldest_full_first(entries))
}

/// Every tracked repository in [`stalest_first`] order. Local only.
pub(crate) fn tracked_sync_order(
    store: &Store,
    now: DateTime<Utc>,
    ttl: Duration,
) -> Result<Vec<RepoName>> {
    let entries = store
        .tracked_status(now, ttl)?
        .into_iter()
        .map(|status| {
            let pass_started_at = match status.partial {
                Some(true) => store.sync_state(&status.tracked.repo)?.pass_started_at,
                _ => None,
            };
            Ok((status, pass_started_at))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(stalest_first(entries))
}

pub fn run(ctx: &mut Context<'_>, args: &SyncArgs) -> Result<Report> {
    if !args.all_tracked && args.repos.is_empty() {
        return Err(ScoutError::Usage(
            "name repositories to sync (owner/repo ...) or pass --all-tracked".into(),
        )
        .into());
    }
    if args.full && ctx.cli.offline {
        return Err(ScoutError::Usage(
            "--full re-lists open issues from GitHub; it cannot run with --offline".into(),
        )
        .into());
    }
    let services = ctx.services()?;
    let repos: Vec<RepoName> = if args.all_tracked {
        let store = services
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ttl = services.config.ttls().issue_index;
        if args.full {
            tracked_full_order(&store, ctx.now, ttl)?
        } else {
            tracked_sync_order(&store, ctx.now, ttl)?
        }
    } else {
        let mut seen = std::collections::BTreeSet::new();
        args.repos
            .iter()
            .filter(|repo| seen.insert(repo.key()))
            .cloned()
            .collect()
    };
    let mut run = sync_repos(
        &services.gateway,
        &services.store,
        &services.config,
        &repos,
        ctx.freshness(),
        args.full,
    )?;
    // Every repository failed: report the failure itself (exit 1).
    if run.reports.is_empty() {
        if let Some(error) = run.first_error.take() {
            return Err(error);
        }
    }

    let mut data = json!({ "repos": run.repos_json()?, "failed": run.failures });
    if args.all_tracked {
        data["order"] = json!(if args.full {
            "oldest_full_first"
        } else {
            "stalest_first"
        });
    }
    let mut report = Report::new(data).records("repos");
    {
        let store = services
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for repo in &repos {
            let mark = store.effective_mark(repo)?;
            report
                .meta
                .remind(reminder_for(repo, mark.as_ref(), ctx.now));
        }
    }
    let metrics = services.gateway.metrics();
    report.meta.requests = metrics.requests;
    report.meta.served_304 = metrics.served_304;
    for sync in &run.reports {
        report.meta.partial |= sync.stale();
        for warning in &sync.warnings {
            report.meta.warn(warning.clone());
        }
    }
    for warning in &run.profile_warnings {
        report.meta.partial = true;
        report.meta.warn(warning.clone());
    }
    for failure in &run.failures {
        report.meta.partial = true;
        report.meta.warn(format!(
            "sync of {} failed: {}",
            failure["repo"].as_str().unwrap_or_default(),
            failure["error"].as_str().unwrap_or_default()
        ));
    }
    if run.reports.iter().any(SyncReport::has_changes) {
        report.exit = Exit::Changes;
    }

    let mut lines: Vec<String> = run
        .reports
        .iter()
        .zip(&run.profiles)
        .map(|(sync, profile)| sync_line(sync, profile))
        .collect();
    if repos.is_empty() {
        lines.push(
            "No tracked repositories; add some with `contrib-scout track add owner/repo`.".into(),
        );
    }
    report.human = lines;
    Ok(report)
}

fn sync_line(sync: &SyncReport, profile: &ProfileRefresh) -> String {
    use contrib_scout_core::index::SyncSkip;
    let mut line = match sync.skipped {
        Some(SyncSkip::Offline) => format!("{}: skipped (offline)", sync.repo),
        Some(SyncSkip::Fresh) if sync.full => format!(
            "{}: skipped (another agent completed a full listing meanwhile)",
            sync.repo
        ),
        Some(SyncSkip::Fresh) => format!("{}: up to date (synced within the TTL)", sync.repo),
        Some(SyncSkip::Locked) => format!("{}: skipped (another agent is syncing)", sync.repo),
        None => {
            let mut line = format!(
                "{}: {}{} new, {} updated, {} unchanged, {} PRs skipped",
                sync.repo,
                if sync.full { "full pass, " } else { "" },
                sync.new_issues,
                sync.updated - sync.new_issues,
                sync.unchanged,
                sync.skipped_prs,
            );
            if sync.full {
                line.push_str(&format!(", {} gained an indexed body", sync.bodies_indexed));
            }
            line.push_str(&format!(
                " ({} request{})",
                sync.requests,
                if sync.requests == 1 { "" } else { "s" }
            ));
            if sync.partial {
                line.push_str(if sync.full {
                    " [partial: run sync --full again to resume]"
                } else {
                    " [partial: run sync again to resume]"
                });
            }
            line
        }
    };
    match (profile.status, profile.reason.as_deref()) {
        (ProfileStatus::Skipped, Some("offline")) => {}
        (ProfileStatus::Cached, _) => line.push_str("; metadata cached"),
        (ProfileStatus::Fetched, _) => line.push_str(&format!(
            "; metadata refreshed ({} request{})",
            profile.requests,
            if profile.requests == 1 { "" } else { "s" }
        )),
        (ProfileStatus::Skipped, reason) => line.push_str(&format!(
            "; metadata skipped ({})",
            reason.unwrap_or_default()
        )),
        (ProfileStatus::Stale, _) => {
            line.push_str("; metadata not refreshed, older copy kept (see warnings)")
        }
        (ProfileStatus::Failed, _) => line.push_str("; metadata failed (see warnings)"),
    }
    line
}

#[cfg(test)]
mod tests {
    //! The CLI builds only the gh/HTTP transports, so the sync + profile
    //! orchestration is tested here against `FixtureTransport`.
    use super::*;
    use contrib_scout_core::gateway::{Budget, HostPolicy};
    use contrib_scout_core::models::{Evidence, PolicyMark, PolicyScope};
    use contrib_scout_core::store::Store;
    use contrib_scout_core::transport::{ApiResponse, FixtureTransport};

    const ISSUES: &str = "/repos/o/r/issues?state=open&sort=updated&direction=asc&per_page=100";
    const PROFILE: &str = "/repos/o/r";

    struct Harness {
        fixture: Arc<FixtureTransport>,
        store: SharedStore,
        gateway: Arc<Gateway>,
    }

    fn harness_on(store: SharedStore, budget: u32) -> Harness {
        let fixture = Arc::new(FixtureTransport::new());
        let policy = HostPolicy {
            max_attempts: 1,
            ..HostPolicy::default()
        };
        let gateway = Gateway::new(fixture.clone(), policy, Budget::new(budget))
            .with_cache(store.clone())
            .with_sleep(Arc::new(|_| {}));
        Harness {
            fixture,
            store,
            gateway: Arc::new(gateway),
        }
    }

    fn harness(budget: u32) -> Harness {
        harness_on(Store::memory().unwrap().shared(), budget)
    }

    fn repo() -> RepoName {
        "o/r".parse().unwrap()
    }

    fn issues_page() -> ApiResponse {
        ApiResponse::json(
            200,
            &json!([{
                "number": 1,
                "title": "Issue 1",
                "state": "open",
                "labels": [{"name": "good first issue"}],
                "assignees": [],
                "assignee": null,
                "comments": 0,
                "created_at": "2026-11-01T00:00:00Z",
                "updated_at": "2026-11-20T00:00:00Z",
                "user": {"login": "reporter"},
                "body": "Body",
                "html_url": "https://github.com/o/r/issues/1",
            }]),
        )
    }

    fn repo_body() -> ApiResponse {
        ApiResponse::json(
            200,
            &json!({
                "full_name": "o/r",
                "description": "demo",
                "archived": false,
                "fork": false,
                "license": {"spdx_id": "MIT"},
                "default_branch": "main",
                "language": "Rust",
                "topics": ["cli"],
                "stargazers_count": 7,
                "pushed_at": "2026-11-20T00:00:00Z",
            }),
        )
        .with_etag("\"r1\"")
    }

    fn sync(h: &Harness, mode: Freshness) -> SyncRun {
        sync_repos(
            &h.gateway,
            &h.store,
            &Config::default(),
            &[repo()],
            mode,
            false,
        )
        .unwrap()
    }

    fn stored_language(h: &Harness) -> Option<String> {
        let store = h.store.lock().unwrap();
        store
            .repo(&repo())
            .unwrap()
            .and_then(|(p, _)| p.data.language)
    }

    #[test]
    fn first_sync_stores_the_metadata_profile_with_one_extra_request() {
        let h = harness(10);
        h.fixture.expect_get(ISSUES, issues_page());
        h.fixture.expect_get(PROFILE, repo_body());
        let run = sync(&h, Freshness::Default);
        h.fixture.assert_drained();
        assert_eq!(h.fixture.request_count(), 2, "issues + one profile request");
        assert_eq!(run.reports[0].new_issues, 1);
        assert_eq!(run.reports[0].requests, 1);
        assert_eq!(run.profiles[0].status, ProfileStatus::Fetched);
        assert_eq!(run.profiles[0].requests, 1);
        assert!(
            run.profile_warnings.is_empty(),
            "{:?}",
            run.profile_warnings
        );
        assert_eq!(stored_language(&h).as_deref(), Some("Rust"));
        // No activity (GraphQL) is computed by sync.
        assert!(h.store.lock().unwrap().activity(&repo()).unwrap().is_none());

        let repos = run.repos_json().unwrap();
        assert_eq!(repos[0]["repo"], "o/r");
        assert_eq!(repos[0]["new_issues"], 1, "SyncReport fields are kept");
        assert_eq!(repos[0]["profile"]["status"], "fetched");
        assert_eq!(repos[0]["profile"]["requests"], 1);
        assert!(repos[0]["profile"].get("error").is_none());
    }

    #[test]
    fn second_sync_within_ttls_sends_zero_requests() {
        let h = harness(10);
        h.fixture.expect_get(ISSUES, issues_page());
        h.fixture.expect_get(PROFILE, repo_body());
        sync(&h, Freshness::Default);
        let before = h.fixture.request_count();

        // Same store, new invocation (fresh budget): both within their TTLs.
        let again = harness_on(h.store.clone(), 10);
        let run = sync(&again, Freshness::Default);
        assert_eq!(again.fixture.request_count(), 0);
        assert_eq!(h.fixture.request_count(), before);
        assert_eq!(
            run.reports[0].skipped,
            Some(contrib_scout_core::index::SyncSkip::Fresh)
        );
        assert_eq!(run.profiles[0].status, ProfileStatus::Cached);
        assert_eq!(run.profiles[0].requests, 0);
        assert!(run.profile_warnings.is_empty());
    }

    #[test]
    fn profile_failure_does_not_fail_the_issue_sync() {
        let h = harness(10);
        h.fixture.expect_get(ISSUES, issues_page());
        h.fixture.expect_network_down(PROFILE);
        let run = sync(&h, Freshness::Default);
        h.fixture.assert_drained();
        assert!(run.first_error.is_none());
        assert!(run.failures.is_empty());
        assert_eq!(run.reports[0].new_issues, 1, "issues were indexed");
        assert_eq!(run.profiles[0].status, ProfileStatus::Failed);
        assert_eq!(run.profiles[0].requests, 1);
        assert!(run.profiles[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("network")));
        assert_eq!(run.profile_warnings.len(), 1, "{:?}", run.profile_warnings);
        assert!(run.profile_warnings[0].contains("o/r"));
        assert_eq!(stored_language(&h), None);
        assert_eq!(run.repos_json().unwrap()[0]["profile"]["status"], "failed");
    }

    #[test]
    fn expired_profile_with_failed_refresh_is_reported_stale() {
        let config = Config {
            repo_ttl: "0s".into(),
            ..Config::default()
        };
        let h = harness(10);
        h.fixture.expect_get(ISSUES, issues_page());
        h.fixture.expect_get(PROFILE, repo_body());
        sync_repos(
            &h.gateway,
            &h.store,
            &config,
            &[repo()],
            Freshness::Default,
            false,
        )
        .unwrap();

        let again = harness_on(h.store.clone(), 10);
        again.fixture.expect_network_down(PROFILE);
        let run = sync_repos(
            &again.gateway,
            &again.store,
            &config,
            &[repo()],
            Freshness::Default,
            false,
        )
        .unwrap();
        again.fixture.assert_drained();
        assert_eq!(
            run.profiles[0].status,
            ProfileStatus::Stale,
            "{:?}",
            run.profiles
        );
        assert!(run.profiles[0].error.is_some());
        assert_eq!(run.profile_warnings.len(), 1, "{:?}", run.profile_warnings);
        assert_eq!(
            stored_language(&again).as_deref(),
            Some("Rust"),
            "old copy kept"
        );
        assert_eq!(run.repos_json().unwrap()[0]["profile"]["status"], "stale");
    }

    #[test]
    fn profile_respects_the_request_budget() {
        let h = harness(1);
        h.fixture.expect_get(ISSUES, issues_page());
        let run = sync(&h, Freshness::Default);
        h.fixture.assert_drained();
        assert_eq!(
            h.fixture.request_count(),
            1,
            "the budget covers only the issues"
        );
        assert_eq!(run.reports[0].new_issues, 1);
        assert_eq!(run.profiles[0].status, ProfileStatus::Skipped);
        assert_eq!(run.profiles[0].reason.as_deref(), Some("budget_exhausted"));
        assert_eq!(run.profile_warnings.len(), 1);
    }

    #[test]
    fn offline_and_banned_repositories_send_no_profile_request() {
        let h = harness(10);
        let run = sync(&h, Freshness::Offline);
        assert_eq!(h.fixture.request_count(), 0);
        assert_eq!(run.profiles[0].reason.as_deref(), Some("offline"));

        let now = chrono::Utc::now();
        h.store
            .lock()
            .unwrap()
            .put_mark(&PolicyMark {
                target: "o".parse().unwrap(),
                stance: Stance::Bans,
                scope: PolicyScope::default(),
                requirements: Vec::new(),
                evidence: vec![Evidence {
                    path: "CONTRIBUTING.md".into(),
                    lines: None,
                    url: "https://github.com/o/.github/blob/x/CONTRIBUTING.md".into(),
                    excerpt: "No AI.".into(),
                }],
                note: "org bans AI".into(),
                marked_by: "agent-a".parse().unwrap(),
                marked_at: now,
                expires_at: now + chrono::TimeDelta::days(90),
            })
            .unwrap();
        h.fixture.expect_get(ISSUES, issues_page());
        let run = sync(&h, Freshness::Default);
        h.fixture.assert_drained();
        assert_eq!(h.fixture.request_count(), 1, "issues only");
        assert_eq!(run.profiles[0].reason.as_deref(), Some("policy_bans"));
        assert!(run.profile_warnings.is_empty());
    }

    #[test]
    fn full_sync_reports_a_full_pass_and_the_bodies_it_indexed() {
        let h = harness(10);
        {
            // Issue 1 indexed before excerpts existed (no `body` key), and a
            // completed first pass.
            let mut raw = serde_json::from_slice::<Value>(&issues_page().body).unwrap()[0].clone();
            raw.as_object_mut().unwrap().remove("body");
            let row =
                contrib_scout_core::index::parse_issue_row(&repo(), &raw, Utc::now()).unwrap();
            let mut store = h.store.lock().unwrap();
            store.save_issues(&[(row, raw)]).unwrap();
            let at = Utc::now() - chrono::TimeDelta::hours(2);
            store
                .save_sync_state(
                    &repo(),
                    &SyncState {
                        since: Some(at),
                        last_full_at: Some(at),
                        last_sync_at: Some(at),
                        ..SyncState::default()
                    },
                )
                .unwrap();
        }
        h.fixture.expect_get(ISSUES, issues_page());
        h.fixture.expect_get(PROFILE, repo_body());
        let run = sync_repos(
            &h.gateway,
            &h.store,
            &Config::default(),
            &[repo()],
            Freshness::Default,
            true,
        )
        .unwrap();
        h.fixture.assert_drained();
        let report = &run.reports[0];
        assert!(report.full && !report.first_pass && !report.partial);
        assert!(!report.has_changes(), "only the body was indexed");
        let repos = run.repos_json().unwrap();
        assert_eq!(repos[0]["full"], true);
        assert_eq!(repos[0]["bodies_indexed"], 1);
        assert_eq!(repos[0]["new_refs"], json!([]));
        let line = sync_line(report, &run.profiles[0]);
        assert!(
            line.starts_with("o/r: full pass, 0 new, 0 updated, 1 unchanged")
                && line.contains("1 gained an indexed body (1 request)"),
            "{line}"
        );

        let partial = SyncReport {
            partial: true,
            ..report.clone()
        };
        let line = sync_line(&partial, &run.profiles[0]);
        assert!(
            line.contains("[partial: run sync --full again to resume]"),
            "{line}"
        );
        let incremental = SyncReport {
            full: false,
            ..report.clone()
        };
        let line = sync_line(&incremental, &run.profiles[0]);
        assert!(
            !line.contains("full pass") && !line.contains("indexed body"),
            "{line}"
        );
    }

    #[test]
    fn oldest_full_first_orders_first_passes_then_unfinished_then_oldest() {
        let now = Utc::now();
        let ago = |hours: i64| Some(now - chrono::TimeDelta::hours(hours));
        let listed = vec![
            (
                "o/cut",
                SyncState {
                    last_full_at: ago(1),
                    full_cursor: ago(30),
                    ..SyncState::default()
                },
            ),
            (
                "o/fresh",
                SyncState {
                    last_full_at: ago(1),
                    ..SyncState::default()
                },
            ),
            ("o/never", SyncState::default()),
            (
                "o/old",
                SyncState {
                    last_full_at: ago(5),
                    ..SyncState::default()
                },
            ),
            // A first pass cut short: `--full` is its first pass.
            (
                "o/started",
                SyncState {
                    since: ago(3),
                    partial: true,
                    ..SyncState::default()
                },
            ),
        ];
        let order: Vec<String> = oldest_full_first(
            listed
                .into_iter()
                .map(|(name, state)| (name.parse().unwrap(), state))
                .collect(),
        )
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(order, ["o/never", "o/started", "o/cut", "o/old", "o/fresh"]);
    }

    type Entry = (TrackedStatus, Option<DateTime<Utc>>);

    /// A tracked repository's status; times are hours ago.
    fn entry(name: &str, partial: Option<bool>, synced: Option<i64>, pass: Option<i64>) -> Entry {
        let now = chrono::Utc::now();
        let ago = |hours: i64| now - chrono::TimeDelta::hours(hours);
        let status = TrackedStatus {
            tracked: contrib_scout_core::store::TrackedRepo {
                repo: name.parse().unwrap(),
                added_by: None,
                added_at: ago(24),
            },
            last_sync_at: synced.map(ago),
            partial,
            open_issues: partial.map(|_| 0),
            stale: true,
        };
        (status, pass.map(ago))
    }

    #[test]
    fn stalest_first_orders_never_synced_then_unfinished_then_oldest() {
        // `tracked_status` lists by name; ties keep that order.
        let listed = vec![
            entry("o/also-never", None, None, None),
            // Refused just now, but its unfinished pass is the oldest.
            entry("o/cut", Some(true), Some(0), Some(4)),
            entry("o/fresh", Some(false), Some(1), None),
            entry("o/never", None, None, None),
            entry("o/old", Some(false), Some(5), None),
            entry("o/older-cut", Some(true), Some(3), Some(3)),
            // No `pass_started_at` stored: falls back to `last_sync_at`.
            entry("o/legacy-cut", Some(true), Some(2), None),
        ];
        let order: Vec<String> = stalest_first(listed)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            order,
            [
                "o/also-never",
                "o/never",
                "o/cut",
                "o/older-cut",
                "o/legacy-cut",
                "o/old",
                "o/fresh"
            ]
        );
    }

    /// Tracks `n` repositories (`o/r00`, `o/r01`, ...) in a fresh store.
    fn tracked_store(n: usize) -> (SharedStore, Vec<RepoName>) {
        let store = Store::memory().unwrap().shared();
        let names: Vec<RepoName> = (0..n)
            .map(|i| format!("o/r{i:02}").parse().unwrap())
            .collect();
        {
            let mut store = store.lock().unwrap();
            for repo in &names {
                store.add_tracked(repo, None, chrono::Utc::now()).unwrap();
            }
        }
        (store, names)
    }

    /// Moves every stored sync time `minutes` into the past, as if the
    /// scheduler's next run came that much later.
    fn age(store: &SharedStore, names: &[RepoName], minutes: i64) {
        let back =
            |at: Option<DateTime<Utc>>| at.map(|at| at - chrono::TimeDelta::minutes(minutes));
        let mut store = store.lock().unwrap();
        for repo in names {
            let state = store.sync_state(repo).unwrap();
            if state == contrib_scout_core::store::SyncState::default() {
                continue; // never synced
            }
            let aged = contrib_scout_core::store::SyncState {
                since: back(state.since),
                last_full_at: back(state.last_full_at),
                last_sync_at: back(state.last_sync_at),
                partial: state.partial,
                pass_started_at: back(state.pass_started_at),
                full_cursor: state.full_cursor,
            };
            store.save_sync_state(repo, &aged).unwrap();
        }
    }

    /// One scheduled `--all-tracked` run with `budget` requests, each enough
    /// for one repository's issue listing; returns the repositories whose
    /// pass completed with requests, in sync order. Then ages the store.
    fn scheduled_run(
        store: &SharedStore,
        names: &[RepoName],
        config: &Config,
        budget: u32,
    ) -> Vec<RepoName> {
        let h = harness_on(store.clone(), budget);
        for _ in 0..budget {
            h.fixture.expect_any_get(issues_page());
        }
        let order = {
            let store = h.store.lock().unwrap();
            tracked_sync_order(&store, chrono::Utc::now(), config.ttls().issue_index).unwrap()
        };
        assert_eq!(order.len(), names.len());
        let run = sync_repos(
            &h.gateway,
            &h.store,
            config,
            &order,
            Freshness::Default,
            false,
        )
        .unwrap();
        let served = run
            .reports
            .iter()
            .filter(|report| report.skipped.is_none() && !report.partial && report.requests > 0)
            .map(|report| report.repo.clone())
            .collect();
        age(store, names, 30);
        served
    }

    #[test]
    fn all_tracked_rotates_through_every_repository_under_a_small_budget() {
        // Everything is always stale; the budget covers one issue listing.
        let config = Config {
            issue_index_ttl: "0s".into(),
            ..Config::default()
        };
        let (store, names) = tracked_store(3);
        let served: Vec<String> = (0..6)
            .flat_map(|_| scheduled_run(&store, &names, &config, 1))
            .map(|repo| repo.to_string())
            .collect();
        // Name order would serve o/r00 every time; ordering unfinished
        // passes by `last_sync_at` would never reach o/r02.
        assert_eq!(
            served,
            ["o/r00", "o/r01", "o/r02", "o/r00", "o/r01", "o/r02"]
        );
    }

    #[test]
    fn all_tracked_serves_every_repository_within_bounded_runs() {
        // The documented schedule: every 30 minutes with the default 1h TTL,
        // but the budget covers only 2 of 12 repositories per run.
        let config = Config::default();
        let (store, names) = tracked_store(12);
        let mut counts = vec![0usize; names.len()];
        let mut all_served_after = None;
        for run in 1..=12 {
            for repo in scheduled_run(&store, &names, &config, 2) {
                counts[names.iter().position(|name| *name == repo).unwrap()] += 1;
            }
            if all_served_after.is_none() && counts.iter().all(|count| *count > 0) {
                all_served_after = Some(run);
            }
        }
        assert_eq!(all_served_after, Some(6), "12 repositories, 2 per run");
        assert!(counts.iter().all(|count| *count == 2), "{counts:?}");
    }
}
