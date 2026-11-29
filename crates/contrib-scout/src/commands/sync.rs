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

use super::Context;
use crate::render::{Exit, Report};
use anyhow::Result;
use clap::Args;
use contrib_scout_core::config::Config;
use contrib_scout_core::gateway::Gateway;
use contrib_scout_core::index::{GitHubIndexer, IssueIndexer, SyncReport};
use contrib_scout_core::models::Stance;
use contrib_scout_core::policy::reminder_for;
use contrib_scout_core::profile::{GitHubProfiler, RepoProfiler};
use contrib_scout_core::store::SharedStore;
use contrib_scout_core::{Freshness, RepoName, ScoutError};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, PoisonError};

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
        match indexer.sync(repo, freshness) {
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

pub fn run(ctx: &mut Context<'_>, args: &SyncArgs) -> Result<Report> {
    if !args.all_tracked && args.repos.is_empty() {
        return Err(ScoutError::Usage(
            "name repositories to sync (owner/repo ...) or pass --all-tracked".into(),
        )
        .into());
    }
    let services = ctx.services()?;
    let repos: Vec<RepoName> = if args.all_tracked {
        let store = services
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store
            .tracked_repos()?
            .into_iter()
            .map(|entry| entry.repo)
            .collect()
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
    )?;
    // Every repository failed: report the failure itself (exit 1).
    if run.reports.is_empty() {
        if let Some(error) = run.first_error.take() {
            return Err(error);
        }
    }

    let mut report =
        Report::new(json!({ "repos": run.repos_json()?, "failed": run.failures })).records("repos");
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
        report.meta.partial |= sync.partial;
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
        Some(SyncSkip::Fresh) => format!("{}: up to date (synced within the TTL)", sync.repo),
        Some(SyncSkip::Locked) => format!("{}: skipped (another agent is syncing)", sync.repo),
        None => {
            let mut line = format!(
                "{}: {} new, {} updated, {} unchanged, {} PRs skipped ({} request{})",
                sync.repo,
                sync.new_issues,
                sync.updated - sync.new_issues,
                sync.unchanged,
                sync.skipped_prs,
                sync.requests,
                if sync.requests == 1 { "" } else { "s" }
            );
            if sync.partial {
                line.push_str(" [partial: run sync again to resume]");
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
        sync_repos(&h.gateway, &h.store, &Config::default(), &[repo()], mode).unwrap()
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
        sync_repos(&h.gateway, &h.store, &config, &[repo()], Freshness::Default).unwrap();

        let again = harness_on(h.store.clone(), 10);
        again.fixture.expect_network_down(PROFILE);
        let run = sync_repos(
            &again.gateway,
            &again.store,
            &config,
            &[repo()],
            Freshness::Default,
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
}
