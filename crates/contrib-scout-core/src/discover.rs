//! Discovery pipeline and local candidates (§7). Step 4 owns this file.
//!
//! Cheapest first, stop at the first elimination:
//! search (cached `search_ttl` in `discover_runs`, one page) → local policy
//! marks (zero requests; `Bans` excluded and counted unless `include_marked`)
//! → repo metadata (drop archived, forks, topic mismatches, and repos not
//! pushed for [`STALE_DAYS`]) → activity (skipped for `Bans` repos) → issue
//! index ([`IssueIndexer::sync`], then local rows) → local scoring. Unmarked
//! repos are listed with an `unmarked` reminder. Discovery never fetches
//! policy text.
//!
//! # Scoring (0–100, see [`repo_score`] and [`issue_score`])
//! Repository part (0–50), from the profile's activity:
//! - external PR merge rate × 20 (unknown: 8);
//! - median maintainer first response: ≤1d 15, ≤7d 10, ≤30d 5, slower 0 (unknown: 5);
//! - last maintainer activity: ≤30d 15, ≤90d 8, ≤365d 3, older 0
//!   (unknown: same scale on `pushed_at`, halved).
//!
//! Issue part (0–50):
//! - labels: a beginner label (`good first issue`, `beginner`, `easy`, …) 15,
//!   `help wanted` 10 (both: 25);
//! - freshness of `updated_at`: ≤7d 15, ≤30d 10, ≤90d 5, older 0;
//! - comments (less contention is better): 0 → 10, ≤3 → 7, ≤10 → 3, more 0.
//!
//! `shortlist`-marked issues rank first regardless of score and are exempt
//! from `min_score`; active `skip`-marked issues are excluded unless
//! `include_marked` (§5b).
//!
//! Issues carrying a label the effective (repo, else org) policy mark lists in
//! `scope.forbidden_labels` are excluded the same way and counted in
//! `excluded_forbidden_label`, compared with
//! [`PolicyScope::forbids_label`](crate::models::PolicyScope::forbids_label),
//! the gate's own check; with `include_marked` they are listed with
//! `forbidden_label` set.
//!
//! `candidates` also hides issues with a live claim (§9: `active` or
//! `submitted`, lease unexpired) held by another agent — every claimed issue
//! when the caller has no agent id — unless `include_claimed`, and counts them
//! in `excluded_claimed`; listed issues with a live claim carry it in `claim`.
//!
//! Issues with assignees are never listed, even with `include_marked`; both
//! commands count them in `excluded_assigned`, ahead of every other issue
//! exclusion, once the pull-request, label, archived/fork and language filters
//! have passed.
//!
//! # Triage (LI-018)
//! Every candidate carries a [`Triage`] fact derived from its live issue mark
//! (no judgement): `new` (no live mark: none, or expired), `changed` (a live
//! mark with `changed_since_mark`), `shortlisted` or `skipped` (a live mark,
//! unchanged). [`Pipeline::inbox`] lists the `new` and `changed` issues that
//! pass the `candidates` exclusions (assigned, `Bans`, forbidden label, claimed
//! by another agent), and counts the rest; zero requests.
//!
//! # Repository marks
//! A repository marked `skip` ([`RepoMark`]) is set aside like a `Bans` one,
//! with zero requests: `discover` drops it at the policy-mark stage (in
//! `excluded`, reason `marked skip: <note>`, counted in
//! `excluded_repo_skipped`), `candidates` counts its issues in
//! `excluded_repo_skipped`, both unless `include_marked`, and the inbox counts
//! them in `counts.repo_skipped`. Listed issues carry their repository's mark
//! in `repo_mark`; `candidates` lists issues of `good` repositories right
//! after the shortlisted ones.

use crate::config::Config;
use crate::error::{Result, ScoutError};
use crate::freshness::Freshness;
use crate::gateway::Gateway;
use crate::index::{GitHubIndexer, IssueIndexer, SyncSkip};
use crate::models::{
    normalize_label, AgentId, Claim, ClaimStatus, IssueRef, IssueRow, ParseError, PolicyMark,
    Reminder, RepoActivity, RepoName, RepoProfile, Stance,
};
use crate::policy::reminders::reminder_for;
use crate::profile::{GitHubProfiler, RepoProfiler};
use crate::repo_marks::{unreadable_repo_mark, RepoMark};
use crate::store::repos::{IndexedIssue, StoredIssueMark};
use crate::store::{DiscoverRun, SharedStore, Store};
use crate::transport::ApiRequest;
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, MutexGuard};

/// Label searched for when `discover` gets no `--label`.
pub const DEFAULT_LABEL: &str = "good first issue";
/// Results per search page; discovery reads one page per run.
pub const SEARCH_PER_PAGE: u32 = 100;
/// Repositories not pushed (metadata) or without maintainer activity for this long are dropped.
pub const STALE_DAYS: i64 = 365;
/// External PRs needed before a 0% merge rate eliminates a repository.
pub const MIN_MERGE_SAMPLE: u32 = 5;
/// Candidate issues listed per discovered repository.
pub const CANDIDATES_PER_REPO: usize = 10;

/// `discover` arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverQuery {
    pub language: Option<String>,
    /// Matched against the repository's topics at the metadata stage (the
    /// issue search API has no topic qualifier), so it costs no extra request.
    pub topic: Option<String>,
    /// Issue labels, OR-ed; empty means [`DEFAULT_LABEL`].
    pub labels: Vec<String>,
    /// Maximum repositories kept.
    pub limit: u32,
    /// Print the plan and estimated request count instead of running ([`Discovery::plan`]).
    pub explain: bool,
    /// Do not exclude `Bans` repos, `skip`-marked issues, or issues with a
    /// label the policy mark forbids.
    pub include_marked: bool,
}

impl DiscoverQuery {
    pub fn effective_labels(&self) -> Vec<String> {
        if self.labels.is_empty() {
            vec![DEFAULT_LABEL.to_owned()]
        } else {
            self.labels.clone()
        }
    }
}

/// Pipeline stage at which a repository was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Search,
    PolicyMark,
    Metadata,
    Activity,
    Index,
    Score,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exclusion {
    pub repo: RepoName,
    pub stage: Stage,
    pub reason: String,
}

/// The issue mark that applied to a candidate (§5b).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMark {
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub note: String,
    pub marked_by: String,
    pub marked_at: DateTime<Utc>,
    /// `updated_at` or the comment count changed since the mark's snapshot.
    pub changed_since_mark: bool,
}

impl CandidateMark {
    fn from_stored(mark: &StoredIssueMark, row: &IssueRow) -> Self {
        Self {
            verdict: mark.verdict.clone(),
            reason: mark.reason.clone(),
            note: mark.note.clone(),
            marked_by: mark.marked_by.clone(),
            marked_at: mark.marked_at,
            changed_since_mark: mark.changed_since(row),
        }
    }

    pub fn is_shortlist(&self) -> bool {
        self.verdict.eq_ignore_ascii_case("shortlist")
    }
}

/// The live local claim on a candidate (§9): status `active` or `submitted`,
/// unexpired, not released.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateClaim {
    pub agent: AgentId,
    pub lease_until: DateTime<Utc>,
    /// `active`, or `submitted` once the holder recorded its PR (`claim submit`).
    pub status: ClaimStatus,
    /// The PR recorded by `claim submit`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

/// Where an issue stands in the shared notebook, from its live issue mark only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Triage {
    /// No live issue mark (none, or expired): nobody has triaged it.
    New,
    /// A live mark (either verdict) whose issue changed since it was marked.
    Changed,
    /// A live, unchanged `shortlist` mark.
    Shortlisted,
    /// A live, unchanged `skip` mark (listed by `candidates` only with `include_marked`).
    Skipped,
}

impl Triage {
    pub const KNOWN: &'static [&'static str] = &["new", "changed", "shortlisted", "skipped"];

    /// The triage of an issue whose live issue mark (if any) is `mark`.
    pub fn of(mark: Option<&CandidateMark>) -> Self {
        match mark {
            None => Self::New,
            Some(mark) if mark.changed_since_mark => Self::Changed,
            Some(mark) if mark.is_shortlist() => Self::Shortlisted,
            Some(_) => Self::Skipped,
        }
    }
}

impl std::str::FromStr for Triage {
    type Err = ParseError;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        match input.trim().to_ascii_lowercase().as_str() {
            "new" => Ok(Self::New),
            "changed" => Ok(Self::Changed),
            "shortlisted" => Ok(Self::Shortlisted),
            "skipped" => Ok(Self::Skipped),
            _ => Err(ParseError {
                what: "triage",
                input: input.to_owned(),
                reason: format!("expected one of {}", Self::KNOWN.join(", ")),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub issue: IssueRow,
    pub score: f64,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<CandidateMark>,
    /// Set by `candidates` when the issue has a live (active or submitted)
    /// claim; `discover` leaves it empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<CandidateClaim>,
    /// The issue's label (as spelled on the issue) that the effective policy
    /// mark forbids for AI work; only listed with `include_marked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forbidden_label: Option<String>,
    /// [`Triage::of`] the issue's live mark (additive, LI-018).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<Triage>,
    /// The start of the issue body as indexed
    /// ([`body_excerpt`](crate::store::issues::body_excerpt)); `None` when the
    /// body is empty or the index row predates excerpts.
    #[serde(default)]
    pub body_excerpt: Option<String>,
    /// Whether the index row reflects the issue body
    /// ([`IndexedIssue::body_indexed`]): `false` for rows indexed before
    /// excerpts existed, so a null `body_excerpt` means "not indexed", not "blank".
    #[serde(default)]
    pub body_indexed: bool,
    /// The repository's `skip` or `good` mark, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_mark: Option<RepoMark>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredRepo {
    pub profile: RepoProfile,
    /// The best candidate's score.
    pub score: f64,
    pub candidates: Vec<Candidate>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoverReport {
    /// The issue search query.
    pub query: String,
    pub repos: Vec<DiscoveredRepo>,
    /// Repos excluded because of a `Bans` mark ("excluded N", §5 step 2).
    pub excluded_marked: u32,
    /// Repos excluded because they are marked `skip` (`repo mark`).
    #[serde(default)]
    pub excluded_repo_skipped: u32,
    /// Issues of kept repositories excluded because they have assignees.
    #[serde(default)]
    pub excluded_assigned: u32,
    /// Issues excluded because of an active `skip` mark (§5b).
    #[serde(default)]
    pub excluded_skipped: u32,
    /// Issues excluded because they carry a label the policy mark forbids for AI.
    #[serde(default)]
    pub excluded_forbidden_label: u32,
    /// Every repository dropped, with the stage and reason.
    #[serde(default)]
    pub excluded: Vec<Exclusion>,
    /// Repositories from the search that a request limit (budget, reserve,
    /// or shared window) kept from being evaluated, in search order: those
    /// after a run stopped at the metadata or activity stage, and those whose
    /// limited index sync left no qualifying indexed issue. `partial` is set
    /// with them; empty for a complete run.
    #[serde(default)]
    pub unchecked: Vec<RepoName>,
    /// Repos not seen in the previous run for this query (exit code 10).
    pub new_repos: u32,
    /// One reminder per repository touched (§5).
    #[serde(default)]
    pub reminders: Vec<Reminder>,
    /// Stale-cache notes and per-repository failures; `partial` is set with them.
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub partial: bool,
}

/// One step of a `discover --explain` plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStage {
    pub stage: Stage,
    pub description: String,
    pub estimated_requests: u32,
}

/// What `discover` would do, computed from local data only (zero requests).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverPlan {
    pub query: String,
    pub search_path: String,
    /// A usable cached search run exists, so its repositories are known.
    pub search_cached: bool,
    /// Repositories from the cached run (empty when not cached).
    pub known_repos: Vec<RepoName>,
    pub stages: Vec<PlanStage>,
    /// Upper bound: assumes no repository is eliminated before the index stage.
    pub estimated_requests: u32,
    #[serde(default)]
    pub reminders: Vec<Reminder>,
}

/// `candidates` arguments; local data only, zero requests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CandidateQuery {
    pub min_score: Option<f64>,
    pub language: Option<String>,
    pub limit: u32,
    pub include_marked: bool,
    /// The calling agent. Issues with a live (active or submitted) claim held by anyone else are
    /// hidden unless `include_claimed`; without an id every claimed issue is.
    #[serde(default)]
    pub agent: Option<AgentId>,
    /// Do not hide issues claimed by other agents.
    #[serde(default)]
    pub include_claimed: bool,
    /// Only these repositories (case-insensitive); empty means all.
    #[serde(default)]
    pub repos: Vec<RepoName>,
    /// The issue must carry every one of these labels (case-insensitive).
    #[serde(default)]
    pub labels: Vec<String>,
    /// Only issues with one of these triages; empty means all.
    #[serde(default)]
    pub triage: Vec<Triage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CandidatesReport {
    pub candidates: Vec<Candidate>,
    /// Issues excluded because they have assignees; checked before every
    /// other exclusion, so these are counted nowhere else.
    #[serde(default)]
    pub excluded_assigned: u32,
    /// Issues excluded because their repository (or org) is marked `Bans`.
    pub excluded_marked: u32,
    /// Issues excluded because their repository is marked `skip` (`repo mark`).
    #[serde(default)]
    pub excluded_repo_skipped: u32,
    /// Issues excluded because of an active `skip` mark.
    #[serde(default)]
    pub excluded_skipped: u32,
    /// Issues excluded because they carry a label the policy mark forbids for AI.
    #[serde(default)]
    pub excluded_forbidden_label: u32,
    /// Issues that passed every other filter but are hidden because another
    /// agent (or, without an agent id, anyone) holds a live (active or
    /// submitted) claim.
    #[serde(default)]
    pub excluded_claimed: u32,
    /// One reminder per repository in the output or excluded by a mark.
    #[serde(default)]
    pub reminders: Vec<Reminder>,
    /// One line per repository left out because its policy mark cannot be
    /// read (fail closed: never shown as unmarked). For `meta.warnings`,
    /// with `meta.partial`; not part of `data`.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

/// `issue inbox` arguments; local data only, zero requests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxQuery {
    /// Only these repositories (case-insensitive); empty means all.
    #[serde(default)]
    pub repos: Vec<RepoName>,
    /// Maximum entries in each of `new` and `changed` (counts are not capped).
    pub limit: u32,
    /// The calling agent, as in [`CandidateQuery::agent`].
    #[serde(default)]
    pub agent: Option<AgentId>,
    /// Order `new` and `changed` by [`spread_key`] of the agent and the issue
    /// instead of newest first, so agents reading the same inbox start from
    /// different issues. Needs `agent`.
    #[serde(default)]
    pub spread: bool,
    /// Only issues of repositories whose cached profile has this primary
    /// language (case-insensitive), as `candidates --lang`.
    #[serde(default)]
    pub language: Option<String>,
}

/// How `issue inbox` ordered `new` and `changed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxOrder {
    /// `new` by `created_at`, `changed` by `updated_at`, newest first.
    #[default]
    Newest,
    /// By [`spread_key`] of the calling agent and the issue (`--spread`).
    AgentHash,
}

/// Open issues of one repository listed by the inbox whose index row has no
/// body ([`Candidate::body_indexed`] false).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcerptsNotIndexed {
    pub repo: RepoName,
    /// How many of its `new` and `changed` issues (before `limit`).
    pub issues: u32,
}

/// FNV-1a 64 of `bytes`, with the published offset basis and prime: fixed
/// here so the `--spread` order never changes across versions.
fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

/// MurmurHash3's 64-bit finalizer (fixed constants). FNV-1a alone barely
/// mixes its last bytes, so refs that differ only in their last digits would
/// sort in nearly the same order for many agent ids.
fn fmix64(mut hash: u64) -> u64 {
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

/// The `issue inbox --spread` sort key: FNV-1a 64 of the ASCII-lower-cased
/// agent id, a newline, and the ASCII-lower-cased `owner/repo#N`, through a
/// fixed finalizer. Stable for a given agent and issue across versions;
/// different agents get unrelated orders.
pub fn spread_key(agent: &AgentId, issue: &IssueRef) -> u64 {
    let text = format!(
        "{}\n{}",
        agent.as_str().to_ascii_lowercase(),
        issue.to_string().to_ascii_lowercase()
    );
    fmix64(fnv1a64(text.as_bytes()))
}

/// How many in-scope issues have each triage (before `limit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCounts {
    pub new: u32,
    pub changed: u32,
    pub shortlisted: u32,
    pub skipped: u32,
    /// Issues left out because their repository is marked `skip` (`repo mark`).
    #[serde(default)]
    pub repo_skipped: u32,
}

/// `issue inbox`: what nobody has triaged yet, and what changed since it was.
/// Every open indexed issue in scope that passes the pull-request and
/// archived/fork filters lands in exactly one of `counts` or `excluded_*`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InboxReport {
    /// `triage: new`, newest `created_at` first.
    pub new: Vec<Candidate>,
    /// `triage: changed`, with the old mark in `mark`; newest `updated_at` first.
    pub changed: Vec<Candidate>,
    pub counts: InboxCounts,
    /// The `candidates` exclusions, checked in the same order and before the
    /// triage, so an excluded issue is in no count.
    pub excluded_assigned: u32,
    pub excluded_marked: u32,
    pub excluded_forbidden_label: u32,
    pub excluded_claimed: u32,
    /// One reminder per repository listed or excluded by a policy mark.
    #[serde(default)]
    pub reminders: Vec<Reminder>,
    /// The order of `new` and `changed`.
    #[serde(default)]
    pub order: InboxOrder,
    /// Per repository, the `new` and `changed` issues whose index row has no
    /// body (indexed before excerpts existed), so their `body_excerpt` is
    /// null without meaning a blank body. Empty when every row has one.
    #[serde(default)]
    pub excerpts_not_indexed: Vec<ExcerptsNotIndexed>,
    /// As [`CandidatesReport::warnings`]; not part of `data`.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

pub trait Discovery {
    fn discover(&self, query: &DiscoverQuery, mode: Freshness) -> Result<DiscoverReport>;

    /// The plan and estimated request count for `discover`, without fetching.
    fn plan(&self, query: &DiscoverQuery, mode: Freshness) -> Result<DiscoverPlan>;

    /// Reads only the local store; must make zero requests (§13).
    fn candidates(&self, query: &CandidateQuery) -> Result<CandidatesReport>;
}

/// Default pipeline over the profiler, indexer, marks, and store.
pub struct Pipeline {
    pub gateway: Arc<Gateway>,
    pub store: SharedStore,
    pub config: Config,
    pub profiler: GitHubProfiler,
    pub indexer: Arc<dyn IssueIndexer>,
}

fn lock(store: &SharedStore) -> MutexGuard<'_, Store> {
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The issue search query for `query` (labels OR-ed, language qualifier).
pub fn search_query(query: &DiscoverQuery) -> String {
    let labels: Vec<String> = query
        .effective_labels()
        .iter()
        .map(|label| format!("\"{}\"", label.replace('"', "")))
        .collect();
    let mut q = format!(
        "is:issue is:open no:assignee archived:false label:{}",
        labels.join(",")
    );
    if let Some(language) = query.language.as_deref().filter(|l| !l.trim().is_empty()) {
        let language = language.trim();
        if language.contains(' ') {
            q.push_str(&format!(" language:\"{}\"", language.replace('"', "")));
        } else {
            q.push_str(&format!(" language:{language}"));
        }
    }
    q
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `GET` path of the single search page for `q`.
pub fn search_path(q: &str) -> String {
    format!(
        "/search/issues?q={}&sort=updated&order=desc&per_page={SEARCH_PER_PAGE}",
        percent_encode(q)
    )
}

fn run_key(q: &str) -> String {
    format!("issues:{q}")
}

/// Repositories of the search items, in first-seen order (PRs skipped).
fn repos_from_search(body: &Value) -> Vec<RepoName> {
    let mut seen = HashSet::new();
    let mut repos = Vec::new();
    for item in body
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if item.get("pull_request").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let Some(url) = item.get("repository_url").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = url.split("/repos/").nth(1) else {
            continue;
        };
        if let Ok(repo) = name.parse::<RepoName>() {
            if seen.insert(repo.key()) {
                repos.push(repo);
            }
        }
    }
    repos
}

/// A time in the future (the clock was wrong when it was written) counts as
/// expired, not as age 0, as in the gateway's `needs_fetch`.
fn age(at: DateTime<Utc>, now: DateTime<Utc>) -> std::time::Duration {
    (now - at).to_std().unwrap_or(std::time::Duration::MAX)
}

fn is_bans(mark: Option<&PolicyMark>) -> bool {
    mark.is_some_and(|mark| mark.stance == Stance::Bans)
}

/// Budget and quota errors stop the whole run; other errors only drop one repo.
fn stops_run(error: &anyhow::Error) -> bool {
    crate::index::is_request_limit(error)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    matches!(ScoutError::find(error), Some(ScoutError::NotFound { .. }))
}

/// `--offline` found nothing cached for the request (the gateway's offline
/// miss), as opposed to a cached 404, which is a recorded answer.
fn is_offline_cache_miss(error: &anyhow::Error) -> bool {
    matches!(
        ScoutError::find(error),
        Some(ScoutError::NotFound { what }) if what.ends_with("(offline)")
    )
}

const BEGINNER_LABELS: &[&str] = &[
    "good first issue",
    "good first bug",
    "first timers only",
    "beginner",
    "beginner friendly",
    "easy",
    "starter",
];

fn recency_points(days: i64, scale: &[(i64, f64)]) -> f64 {
    scale
        .iter()
        .find(|(limit, _)| days <= *limit)
        .map_or(0.0, |(_, points)| *points)
}

/// Repository part of the score (0–50) with human-readable reasons.
pub fn repo_score(profile: &RepoProfile, now: DateTime<Utc>) -> (f64, Vec<String>) {
    let mut reasons = Vec::new();
    let activity = profile.activity.as_ref();
    let merge = match activity.and_then(|a| a.external_pr_merge_rate) {
        Some(rate) => {
            reasons.push(format!(
                "external PR merge rate {:.0}% (n={})",
                rate * 100.0,
                activity.map_or(0, |a| a.sample_size)
            ));
            rate.clamp(0.0, 1.0) * 20.0
        }
        None => 8.0,
    };
    let response = match activity.and_then(|a| a.median_first_response_secs) {
        Some(secs) => {
            let days = secs / 86_400;
            reasons.push(format!(
                "median maintainer first response {}",
                human_secs(secs)
            ));
            if secs <= 86_400 {
                15.0
            } else if days <= 7 {
                10.0
            } else if days <= 30 {
                5.0
            } else {
                0.0
            }
        }
        None => 5.0,
    };
    const RECENCY: &[(i64, f64)] = &[(30, 15.0), (90, 8.0), (365, 3.0)];
    let recency = match activity.and_then(|a| a.maintainer_last_active) {
        Some(at) => {
            let days = (now - at).num_days();
            reasons.push(format!("maintainer active {days}d ago"));
            recency_points(days, RECENCY)
        }
        None => profile.pushed_at.map_or(0.0, |at| {
            recency_points((now - at).num_days(), RECENCY) / 2.0
        }),
    };
    (merge + response + recency, reasons)
}

/// Issue part of the score (0–50) with human-readable reasons.
pub fn issue_score(issue: &IssueRow, now: DateTime<Utc>) -> (f64, Vec<String>) {
    let mut reasons = Vec::new();
    let labels: Vec<String> = issue.labels.iter().map(|l| normalize_label(l)).collect();
    let mut label_points = 0.0;
    if labels.iter().any(|l| BEGINNER_LABELS.contains(&l.as_str())) {
        label_points += 15.0;
        reasons.push("beginner label".to_owned());
    }
    if labels.iter().any(|l| l == "help wanted") {
        label_points += 10.0;
        reasons.push("help wanted".to_owned());
    }
    let days = (now - issue.updated_at).num_days();
    let fresh = recency_points(days, &[(7, 15.0), (30, 10.0), (90, 5.0)]);
    reasons.push(format!("updated {days}d ago"));
    let comments = match issue.comments {
        0 => 10.0,
        1..=3 => 7.0,
        4..=10 => 3.0,
        _ => 0.0,
    };
    reasons.push(format!("{} comments", issue.comments));
    (label_points + fresh + comments, reasons)
}

fn human_secs(secs: u64) -> String {
    match secs {
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

/// Metadata-stage elimination: archived, fork, topic mismatch, or no push for [`STALE_DAYS`].
fn metadata_exclusion(
    profile: &RepoProfile,
    query: &DiscoverQuery,
    now: DateTime<Utc>,
) -> Option<String> {
    if profile.archived {
        return Some("archived".to_owned());
    }
    if profile.fork {
        return Some("fork".to_owned());
    }
    if let Some(topic) = query.topic.as_deref().map(str::trim) {
        if !profile.topics.iter().any(|t| t.eq_ignore_ascii_case(topic)) {
            return Some(format!("no topic {topic:?}"));
        }
    }
    profile
        .pushed_at
        .map(|at| (now - at).num_days())
        .filter(|days| *days > STALE_DAYS)
        .map(|days| format!("not pushed for {days} days"))
}

/// Activity-stage elimination:no maintainer activity for [`STALE_DAYS`], or
/// no external PR merged out of at least [`MIN_MERGE_SAMPLE`].
fn activity_exclusion(activity: &RepoActivity, now: DateTime<Utc>) -> Option<String> {
    if let Some(at) = activity.maintainer_last_active {
        let days = (now - at).num_days();
        if days > STALE_DAYS {
            return Some(format!("no maintainer activity for {days} days"));
        }
    }
    if activity.external_pr_merge_rate == Some(0.0) && activity.sample_size >= MIN_MERGE_SAMPLE {
        return Some(format!(
            "none of the last {} external PRs was merged",
            activity.sample_size
        ));
    }
    None
}

fn sort_candidates(candidates: &mut [Candidate]) {
    candidates.sort_by(|a, b| {
        let shortlist = |c: &Candidate| c.mark.as_ref().is_some_and(CandidateMark::is_shortlist);
        let good = |c: &Candidate| c.repo_mark.as_ref().is_some_and(RepoMark::is_good);
        shortlist(b)
            .cmp(&shortlist(a))
            .then(good(b).cmp(&good(a)))
            .then(b.score.total_cmp(&a.score))
            .then(b.issue.updated_at.cmp(&a.issue.updated_at))
            .then(a.issue.issue.cmp(&b.issue.issue))
    });
}

fn make_candidate(
    indexed: IndexedIssue,
    profile: Option<&RepoProfile>,
    mark: Option<&StoredIssueMark>,
    now: DateTime<Utc>,
) -> Candidate {
    let IndexedIssue {
        row,
        body_excerpt,
        body_indexed,
        ..
    } = indexed;
    let (repo_points, mut reasons) = profile.map_or((0.0, Vec::new()), |p| repo_score(p, now));
    let (issue_points, issue_reasons) = issue_score(&row, now);
    reasons.extend(issue_reasons);
    let mark = mark.map(|m| CandidateMark::from_stored(m, &row));
    if let Some(mark) = mark.as_ref().filter(|m| m.is_shortlist()) {
        reasons.insert(0, format!("shortlisted: {}", mark.note));
    }
    Candidate {
        issue: row,
        score: ((repo_points + issue_points) * 10.0).round() / 10.0,
        reasons,
        triage: Some(Triage::of(mark.as_ref())),
        mark,
        claim: None,
        forbidden_label: None,
        body_excerpt,
        body_indexed,
        repo_mark: None,
    }
}

/// The first of the issue's labels (as spelled on the issue) that the
/// effective policy mark forbids for AI work
/// ([`PolicyScope::forbids_label`](crate::models::PolicyScope::forbids_label)).
fn forbidden_label(row: &IssueRow, mark: Option<&PolicyMark>) -> Option<String> {
    let scope = &mark?.scope;
    row.labels
        .iter()
        .find(|label| scope.forbids_label(label))
        .cloned()
}

/// The cached profile's primary language is `language` (case-insensitive);
/// no profile or no language never matches.
fn language_matches(profile: Option<&RepoProfile>, language: &str) -> bool {
    profile
        .and_then(|p| p.language.as_deref())
        .is_some_and(|l| l.eq_ignore_ascii_case(language.trim()))
}

/// Every label in `wanted` is on the issue, compared case-insensitively.
fn has_all_labels(row: &IssueRow, wanted: &[String]) -> bool {
    wanted.iter().all(|want| {
        let want = want.trim().to_lowercase();
        row.labels.iter().any(|l| l.trim().to_lowercase() == want)
    })
}

impl Pipeline {
    /// The real pipeline: [`GitHubProfiler`] and [`GitHubIndexer`] on `gateway`.
    pub fn new(gateway: Arc<Gateway>, store: SharedStore, config: Config) -> Self {
        let indexer = Arc::new(GitHubIndexer {
            gateway: gateway.clone(),
            store: store.clone(),
            config: config.clone(),
        });
        Self {
            profiler: GitHubProfiler::new(gateway.clone(), store.clone(), config.clone()),
            gateway,
            store,
            config,
            indexer,
        }
    }

    /// Replaces the issue indexer (tests use a fake).
    pub fn with_indexer(mut self, indexer: Arc<dyn IssueIndexer>) -> Self {
        self.indexer = indexer;
        self
    }

    /// The cached run if usable in `mode` without a request.
    fn usable_run(
        &self,
        q: &str,
        mode: Freshness,
        now: DateTime<Utc>,
    ) -> Result<Option<DiscoverRun>> {
        let run = lock(&self.store).discover_run(&run_key(q))?;
        Ok(run.and_then(|run| {
            let usable = mode == Freshness::Offline
                || !mode.needs_fetch(Some(age(run.fetched_at, now)), self.config.ttls().search);
            usable.then_some(run.data)
        }))
    }

    fn marks_for(&self, repos: &[RepoName]) -> Result<HashMap<String, PolicyMark>> {
        Ok(lock(&self.store)
            .effective_marks(repos)?
            .into_iter()
            .map(|(repo, mark)| (repo.key(), mark))
            .collect())
    }

    /// `issue inbox` (LI-018): the open indexed issues nobody has triaged
    /// (`new`) and the marked ones that changed since (`changed`), after the
    /// `candidates` exclusions; local data only, zero requests.
    pub fn inbox(&self, query: &InboxQuery) -> Result<InboxReport> {
        let now = Utc::now();
        let caller = query.agent.as_ref();
        let spread_agent = match (query.spread, caller) {
            (false, _) => None,
            (true, Some(agent)) => Some(agent),
            (true, None) => return Err(ScoutError::Usage(
                "--spread orders the inbox by agent id; pass --agent ID or set CONTRIB_SCOUT_AGENT"
                    .into(),
            )
            .into()),
        };
        let LocalView {
            rows,
            issue_marks,
            claims,
            marks,
            unreadable,
            profiles,
            repo_marks,
            repo_mark_warnings,
        } = local_view(&lock(&self.store), &query.repos, caller, now)?;
        let mut report = InboxReport {
            new: Vec::new(),
            changed: Vec::new(),
            counts: InboxCounts::default(),
            excluded_assigned: 0,
            excluded_marked: 0,
            excluded_forbidden_label: 0,
            excluded_claimed: 0,
            reminders: Vec::new(),
            order: if spread_agent.is_some() {
                InboxOrder::AgentHash
            } else {
                InboxOrder::Newest
            },
            excerpts_not_indexed: Vec::new(),
            warnings: Vec::new(),
        };
        let mut remind: BTreeMap<String, RepoName> = BTreeMap::new();
        let mut omitted = Omitted::default();
        let mut not_indexed: BTreeMap<String, ExcerptsNotIndexed> = BTreeMap::new();
        for indexed in rows {
            if indexed.is_pull_request {
                continue;
            }
            let repo = indexed.row.issue.repo.clone();
            let profile = profiles.get(&repo.key());
            if profile.is_some_and(|p| p.archived || p.fork) {
                continue;
            }
            // Before `--lang`, so the warning is never filtered away.
            if omitted.check(&repo, &unreadable) {
                continue;
            }
            if let Some(language) = query.language.as_deref() {
                if !language_matches(profile, language) {
                    continue;
                }
            }
            if !indexed.row.assignees.is_empty() {
                report.excluded_assigned += 1;
                continue;
            }
            let policy = marks.get(&repo.key());
            if is_bans(policy) {
                report.excluded_marked += 1;
                remind.insert(repo.key(), repo);
                continue;
            }
            let repo_mark = repo_marks.get(&repo.key());
            if repo_mark.is_some_and(RepoMark::is_skip) {
                report.counts.repo_skipped += 1;
                continue;
            }
            if forbidden_label(&indexed.row, policy).is_some() {
                report.excluded_forbidden_label += 1;
                remind.insert(repo.key(), repo);
                continue;
            }
            let key = indexed.row.issue.to_string().to_ascii_lowercase();
            let claim = claims.get(&key);
            if claim.is_some_and(|claim| caller != Some(&claim.agent)) {
                report.excluded_claimed += 1;
                continue;
            }
            let mut candidate = make_candidate(indexed, profile, issue_marks.get(&key), now);
            candidate.repo_mark = repo_mark.cloned();
            candidate.claim = claim.map(|claim| CandidateClaim {
                agent: claim.agent.clone(),
                lease_until: claim.lease_until,
                status: claim.status.clone(),
                pr_url: claim.pr_url.clone(),
            });
            let listed = match candidate.triage {
                Some(Triage::New) => {
                    report.counts.new += 1;
                    &mut report.new
                }
                Some(Triage::Changed) => {
                    report.counts.changed += 1;
                    &mut report.changed
                }
                Some(Triage::Shortlisted) => {
                    report.counts.shortlisted += 1;
                    continue;
                }
                Some(Triage::Skipped) | None => {
                    report.counts.skipped += 1;
                    continue;
                }
            };
            if !candidate.body_indexed {
                not_indexed
                    .entry(repo.key())
                    .or_insert_with(|| ExcerptsNotIndexed {
                        repo: repo.clone(),
                        issues: 0,
                    })
                    .issues += 1;
            }
            listed.push(candidate);
        }
        if let Some(agent) = spread_agent {
            for list in [&mut report.new, &mut report.changed] {
                list.sort_by_cached_key(|c| {
                    (spread_key(agent, &c.issue.issue), c.issue.issue.clone())
                });
            }
        } else {
            report.new.sort_by(|a, b| {
                b.issue
                    .created_at
                    .cmp(&a.issue.created_at)
                    .then(a.issue.issue.cmp(&b.issue.issue))
            });
            report.changed.sort_by(|a, b| {
                b.issue
                    .updated_at
                    .cmp(&a.issue.updated_at)
                    .then(a.issue.issue.cmp(&b.issue.issue))
            });
        }
        report.excerpts_not_indexed = not_indexed.into_values().collect();
        report.warnings = omitted.warnings;
        report.warnings.extend(repo_mark_warnings);
        let limit = usize::try_from(query.limit.max(1)).unwrap_or(usize::MAX);
        report.new.truncate(limit);
        report.changed.truncate(limit);
        for candidate in report.new.iter().chain(&report.changed) {
            let repo = &candidate.issue.issue.repo;
            remind.insert(repo.key(), repo.clone());
        }
        report.reminders = remind
            .values()
            .map(|repo| reminder_for(repo, marks.get(&repo.key()), now))
            .collect();
        Ok(report)
    }
}

/// The local data `candidates` and `inbox` filter, read in one store lock.
struct LocalView {
    rows: Vec<crate::store::repos::IndexedIssue>,
    /// Live issue marks by lower-cased issue ref.
    issue_marks: HashMap<String, StoredIssueMark>,
    /// Live claims by lower-cased issue ref (another agent's wins).
    claims: HashMap<String, Claim>,
    /// Effective policy marks by repository key.
    marks: HashMap<String, PolicyMark>,
    /// Repositories whose effective policy mark cannot be read, by key, with
    /// the reason; their issues are left out (fail closed).
    unreadable: HashMap<String, String>,
    /// Cached profiles (with activity) by repository key.
    profiles: HashMap<String, RepoProfile>,
    /// Repository marks (`skip` / `good`) by repository key.
    repo_marks: HashMap<String, RepoMark>,
    /// One warning per repository mark that cannot be read (left out).
    repo_mark_warnings: Vec<String>,
}

/// Everything `candidates` and `inbox` read, from the local store only.
fn local_view(
    store: &Store,
    repos: &[RepoName],
    caller: Option<&AgentId>,
    now: DateTime<Utc>,
) -> Result<LocalView> {
    let rows = store.open_issues(repos)?;
    let issue_marks: HashMap<String, StoredIssueMark> = store
        .active_issue_marks(now)?
        .into_iter()
        .map(|m| (m.issue.to_string().to_ascii_lowercase(), m))
        .collect();
    // Same "live" definition as the claim store and `gate start`:
    // status active or submitted, and `lease_until > now`. Should one issue ever carry
    // several, a claim held by someone else wins (it is the one that hides).
    let mut claims: HashMap<String, Claim> = HashMap::new();
    for claim in store.claims(None, now)? {
        let key = claim.issue.to_string().to_ascii_lowercase();
        let other = caller != Some(&claim.agent);
        match claims.get(&key) {
            Some(kept) if !other || caller != Some(&kept.agent) => {}
            _ => {
                claims.insert(key, claim);
            }
        }
    }
    let mut repos: BTreeMap<String, RepoName> = BTreeMap::new();
    for indexed in &rows {
        let repo = &indexed.row.issue.repo;
        repos.entry(repo.key()).or_insert_with(|| repo.clone());
    }
    let repo_list: Vec<RepoName> = repos.values().cloned().collect();
    // One repository at a time, so one unreadable policy row (say, written
    // by a newer version) leaves out that repository instead of failing the
    // whole read. A database failure still fails.
    let mut marks: HashMap<String, PolicyMark> = HashMap::new();
    let mut unreadable: HashMap<String, String> = HashMap::new();
    for repo in &repo_list {
        match store.effective_mark(repo) {
            Ok(Some(mark)) => {
                marks.insert(repo.key(), mark);
            }
            Ok(None) => {}
            Err(error) if is_unreadable_row(&error) => {
                unreadable.insert(repo.key(), format!("{error:#}"));
            }
            Err(error) => return Err(error),
        }
    }
    let mut profiles: HashMap<String, RepoProfile> = HashMap::new();
    for repo in &repo_list {
        if let Some((cached, _)) = store.repo(repo)? {
            let mut profile = cached.data;
            profile.activity = store.activity(repo)?;
            profiles.insert(repo.key(), profile);
        }
    }
    let (repo_marks, unreadable_repo_marks) = store.repo_marks_by_key()?;
    Ok(LocalView {
        rows,
        issue_marks,
        claims,
        marks,
        unreadable,
        profiles,
        repo_marks,
        repo_mark_warnings: unreadable_repo_marks
            .into_iter()
            .map(unreadable_repo_mark)
            .collect(),
    })
}

/// A stored row this version cannot parse (for example a policy mark written
/// by a newer version), as opposed to a database failure, which must still
/// fail the command.
pub fn is_unreadable_row(error: &anyhow::Error) -> bool {
    error
        .chain()
        .all(|cause| match cause.downcast_ref::<rusqlite::Error>() {
            None => true,
            Some(sql) => matches!(
                sql,
                rusqlite::Error::InvalidColumnType(..)
                    | rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::IntegralValueOutOfRange(..)
            ),
        })
}

/// Repositories `candidates` or the inbox left out because their policy mark
/// cannot be read, with one warning each.
#[derive(Default)]
struct Omitted {
    seen: HashSet<String>,
    warnings: Vec<String>,
}

impl Omitted {
    /// Whether `repo`'s issues must be left out; warns the first time.
    fn check(&mut self, repo: &RepoName, unreadable: &HashMap<String, String>) -> bool {
        let Some(error) = unreadable.get(&repo.key()) else {
            return false;
        };
        if self.seen.insert(repo.key()) {
            self.warnings.push(format!(
                "left out every issue of {repo}: its policy mark cannot be read ({error}); \
                 it is not shown as unmarked. `contrib-scout policy show {repo}` names the row"
            ));
        }
        true
    }
}

/// Mutable state of one discover run.
struct Run {
    report: DiscoverReport,
    stopped: bool,
}

impl Run {
    fn exclude(&mut self, repo: &RepoName, stage: Stage, reason: impl Into<String>) {
        self.report.excluded.push(Exclusion {
            repo: repo.clone(),
            stage,
            reason: reason.into(),
        });
    }

    fn warn(&mut self, warning: String) {
        self.report.partial = true;
        if !self.report.warnings.contains(&warning) {
            self.report.warnings.push(warning);
        }
    }

    /// Records a failed stage; returns true when the run must stop.
    fn failed(&mut self, repo: &RepoName, stage: Stage, error: &anyhow::Error) -> bool {
        if stops_run(error) {
            self.warn(format!(
                "stopped at {repo} ({stage:?} stage): {error:#}; remaining repositories were not checked"
            ));
            self.stopped = true;
            return true;
        }
        self.warn(format!("{repo}: {stage:?} stage failed: {error:#}"));
        false
    }
}

impl Discovery for Pipeline {
    fn discover(&self, query: &DiscoverQuery, mode: Freshness) -> Result<DiscoverReport> {
        let now = Utc::now();
        let q = search_query(query);
        let mut run = Run {
            report: DiscoverReport {
                query: q.clone(),
                repos: Vec::new(),
                excluded_marked: 0,
                excluded_repo_skipped: 0,
                excluded_assigned: 0,
                excluded_skipped: 0,
                excluded_forbidden_label: 0,
                excluded: Vec::new(),
                unchecked: Vec::new(),
                new_repos: 0,
                reminders: Vec::new(),
                warnings: Vec::new(),
                partial: false,
            },
            stopped: false,
        };

        // Stage 1: search (one page, cached in `discover_runs`).
        let repos = match self.usable_run(&q, mode, now)? {
            Some(cached) => cached.repos,
            None => {
                let previous = lock(&self.store).discover_run(&run_key(&q))?;
                let request = ApiRequest::get(search_path(&q));
                let fetched = self
                    .gateway
                    .get(&request, mode, self.config.ttls().search)?;
                if let Some(note) = &fetched.stale {
                    run.warn(note.clone());
                }
                let body: Value = fetched
                    .response
                    .json_body()
                    .context("parse issue search response")?;
                if body.get("incomplete_results").and_then(Value::as_bool) == Some(true) {
                    run.warn("GitHub reported incomplete search results".to_owned());
                }
                let repos = repos_from_search(&body);
                if let Some(previous) = previous {
                    let known: HashSet<String> =
                        previous.data.repos.iter().map(RepoName::key).collect();
                    run.report.new_repos = repos
                        .iter()
                        .filter(|r| !known.contains(&r.key()))
                        .count()
                        .try_into()
                        .unwrap_or(u32::MAX);
                }
                let saved = DiscoverRun {
                    query_key: run_key(&q),
                    query: q.clone(),
                    params: json!({
                        "language": query.language,
                        "topic": query.topic,
                        "labels": query.effective_labels(),
                        "per_page": SEARCH_PER_PAGE,
                    }),
                    repos: repos.clone(),
                };
                lock(&self.store).save_discover_run(&saved, fetched.fetched_at)?;
                repos
            }
        };

        // Stage 2: local policy marks for every repository (zero requests).
        let marks = self.marks_for(&repos)?;
        let issue_marks: HashMap<String, StoredIssueMark> = lock(&self.store)
            .active_issue_marks(now)?
            .into_iter()
            .map(|m| (m.issue.to_string().to_ascii_lowercase(), m))
            .collect();
        let (repo_marks, unreadable_repo_marks) = lock(&self.store).repo_marks_by_key()?;
        for error in unreadable_repo_marks {
            run.warn(unreadable_repo_mark(error));
        }
        let wanted_labels: Vec<String> = query
            .effective_labels()
            .iter()
            .map(|l| normalize_label(l))
            .collect();
        let limit = usize::try_from(query.limit.max(1)).unwrap_or(usize::MAX);
        let mut limited_empty: HashSet<String> = HashSet::new();
        // `--offline` with nothing cached to judge by: not checked, as under
        // a request limit, rather than excluded.
        let mut offline_unchecked: HashSet<String> = HashSet::new();

        for repo in &repos {
            if run.report.repos.len() >= limit || run.stopped {
                break;
            }
            let mark = marks.get(&repo.key());
            run.report.reminders.push(reminder_for(repo, mark, now));
            let bans = is_bans(mark);
            if bans && !query.include_marked {
                run.report.excluded_marked += 1;
                let note = mark.map(|m| m.note.as_str()).unwrap_or_default();
                run.exclude(repo, Stage::PolicyMark, format!("marked Bans: {note}"));
                continue;
            }
            let repo_mark = repo_marks.get(&repo.key());
            if let Some(skip) = repo_mark.filter(|m| m.is_skip() && !query.include_marked) {
                run.report.excluded_repo_skipped += 1;
                run.exclude(
                    repo,
                    Stage::PolicyMark,
                    format!("marked skip: {}", skip.note),
                );
                continue;
            }

            // Stage 3: metadata.
            let mut profile = match self.profiler.profile(repo, mode) {
                Ok(profile) => profile,
                Err(error) if mode == Freshness::Offline && is_offline_cache_miss(&error) => {
                    offline_unchecked.insert(repo.key());
                    continue;
                }
                Err(error) => {
                    if !run.failed(repo, Stage::Metadata, &error) {
                        run.exclude(repo, Stage::Metadata, format!("{error:#}"));
                    }
                    continue;
                }
            };
            for warning in self.profiler.take_warnings() {
                run.warn(warning);
            }
            if let Some(reason) = metadata_exclusion(&profile, query, now) {
                run.exclude(repo, Stage::Metadata, reason);
                continue;
            }

            // Stage 4: activity (never for Bans repos, §7).
            if !bans {
                match self.profiler.activity(repo, mode) {
                    Ok(activity) => {
                        let excluded = activity_exclusion(&activity, now);
                        profile.activity = Some(activity);
                        if let Some(reason) = excluded {
                            run.exclude(repo, Stage::Activity, reason);
                            continue;
                        }
                    }
                    // Offline without cached activity: score without it.
                    Err(error) if mode == Freshness::Offline && is_not_found(&error) => {}
                    Err(error) => {
                        if run.failed(repo, Stage::Activity, &error) {
                            break;
                        }
                    }
                }
            }

            // Stage 5: issue index. A sync stopped early (budget, quota,
            // network) or skipped for another agent's sync leaves the index
            // possibly stale: candidates are still listed, flagged partial.
            // A repository whose sync hit a request limit and has no
            // qualifying indexed issue was not checked rather than empty.
            let mut limited = false;
            let mut never_indexed_offline = false;
            match self.indexer.sync(repo, mode) {
                Ok(sync) => {
                    limited = sync.limit_reached;
                    // No completed first pass: an interrupted one sets the
                    // watermark but not `last_full_at`.
                    never_indexed_offline = sync.skipped == Some(SyncSkip::Offline)
                        && lock(&self.store).sync_state(repo)?.last_full_at.is_none();
                    if sync.stale() && sync.warnings.is_empty() {
                        run.warn(format!("issue index of {repo} was not fully refreshed"));
                    }
                    for warning in sync.warnings {
                        run.warn(warning);
                    }
                }
                Err(error) => {
                    if run.failed(repo, Stage::Index, &error) {
                        break;
                    }
                }
            }
            let rows = lock(&self.store).open_issues(std::slice::from_ref(repo))?;
            let mut candidates = Vec::new();
            let (mut forbidden_here, mut skipped_here) = (0u32, 0u32);
            for indexed in rows {
                if indexed.is_pull_request
                    || !indexed
                        .row
                        .labels
                        .iter()
                        .any(|l| wanted_labels.contains(&normalize_label(l)))
                {
                    continue;
                }
                if !indexed.row.assignees.is_empty() {
                    run.report.excluded_assigned += 1;
                    continue;
                }
                let forbidden = forbidden_label(&indexed.row, mark);
                if forbidden.is_some() && !query.include_marked {
                    run.report.excluded_forbidden_label += 1;
                    forbidden_here += 1;
                    continue;
                }
                let issue_mark =
                    issue_marks.get(&indexed.row.issue.to_string().to_ascii_lowercase());
                if issue_mark.is_some_and(StoredIssueMark::is_skip) && !query.include_marked {
                    run.report.excluded_skipped += 1;
                    skipped_here += 1;
                    continue;
                }
                let mut candidate = make_candidate(indexed, Some(&profile), issue_mark, now);
                candidate.forbidden_label = forbidden;
                candidate.repo_mark = repo_mark.cloned();
                candidates.push(candidate);
            }
            if candidates.is_empty() && limited {
                limited_empty.insert(repo.key());
                continue;
            }
            if candidates.is_empty() && never_indexed_offline {
                offline_unchecked.insert(repo.key());
                continue;
            }
            if candidates.is_empty() {
                let reason = match (forbidden_here, skipped_here) {
                    (0, 0) => format!(
                        "no indexed open, unassigned issue labelled {}",
                        query.effective_labels().join(" or ")
                    ),
                    (forbidden, 0) => format!(
                        "every matching issue ({forbidden}) carries a label the policy mark forbids for AI"
                    ),
                    (0, skipped) => format!("every matching issue ({skipped}) is skip-marked"),
                    (forbidden, skipped) => format!(
                        "every matching issue ({}) is excluded: {forbidden} with a label the policy mark forbids for AI, {skipped} skip-marked",
                        forbidden + skipped
                    ),
                };
                run.exclude(repo, Stage::Index, reason);
                continue;
            }

            // Stage 6: local scoring.
            sort_candidates(&mut candidates);
            candidates.truncate(CANDIDATES_PER_REPO);
            let score = candidates.first().map_or(0.0, |c| c.score);
            run.report.repos.push(DiscoveredRepo {
                profile,
                score,
                candidates,
            });
        }

        // A stopped run evaluated every repository it kept or excluded; the
        // rest went unchecked, as did those whose index a limit left empty.
        let evaluated: HashSet<String> = run
            .report
            .repos
            .iter()
            .map(|r| r.profile.repo.key())
            .chain(run.report.excluded.iter().map(|e| e.repo.key()))
            .collect();
        run.report.unchecked = repos
            .iter()
            .filter(|repo| {
                limited_empty.contains(&repo.key())
                    || offline_unchecked.contains(&repo.key())
                    || (run.stopped && !evaluated.contains(&repo.key()))
            })
            .cloned()
            .collect();
        if !offline_unchecked.is_empty() {
            run.warn(format!(
                "{} repositories were not checked: --offline, and their metadata or issue \
                 index is not cached (see unchecked); run without --offline to check them",
                offline_unchecked.len()
            ));
        }
        run.report.repos.sort_by(|a, b| b.score.total_cmp(&a.score));
        Ok(run.report)
    }

    fn plan(&self, query: &DiscoverQuery, mode: Freshness) -> Result<DiscoverPlan> {
        let now = Utc::now();
        let q = search_query(query);
        let cached = self.usable_run(&q, mode, now)?;
        let offline = mode == Freshness::Offline;
        let limit = usize::try_from(query.limit.max(1)).unwrap_or(usize::MAX);
        let search_cached = cached.is_some();
        let search_requests = u32::from(!search_cached && !offline);

        let mut reminders = Vec::new();
        let (mut profile_requests, mut activity_requests, mut index_requests) = (0u32, 0u32, 0u32);
        let mut excluded_marked = 0u32;
        let known_repos = cached.map(|run| run.repos).unwrap_or_default();
        if known_repos.is_empty() {
            if !offline {
                let n = u32::try_from(limit).unwrap_or(u32::MAX);
                (profile_requests, activity_requests, index_requests) = (n, n, n);
            }
        } else {
            let marks = self.marks_for(&known_repos)?;
            let mut kept = 0usize;
            for repo in &known_repos {
                if kept >= limit {
                    break;
                }
                let mark = marks.get(&repo.key());
                reminders.push(reminder_for(repo, mark, now));
                let bans = is_bans(mark);
                if bans && !query.include_marked {
                    excluded_marked += 1;
                    continue;
                }
                if offline {
                    kept += 1;
                    continue;
                }
                if self.profiler.profile_is_cached(repo, mode)? {
                    // A cached profile that fails the metadata stage costs nothing more.
                    let cached = lock(&self.store).repo(repo)?;
                    if cached
                        .is_some_and(|(c, _)| metadata_exclusion(&c.data, query, now).is_some())
                    {
                        continue;
                    }
                } else {
                    profile_requests += 1;
                }
                kept += 1;
                if !bans {
                    activity_requests += u32::from(!self.profiler.activity_is_cached(repo, mode)?);
                }
                index_requests += 1;
            }
        }

        let stages = vec![
            PlanStage {
                stage: Stage::Search,
                description: format!(
                    "issue search, one page of {SEARCH_PER_PAGE} ({})",
                    if search_requests == 0 {
                        "cached run"
                    } else {
                        "cached run missing or older than search_ttl"
                    }
                ),
                estimated_requests: search_requests,
            },
            PlanStage {
                stage: Stage::PolicyMark,
                description: format!(
                    "local policy marks, zero requests{}",
                    if query.include_marked {
                        String::new()
                    } else {
                        format!("; Bans repos excluded ({excluded_marked} known)")
                    }
                ),
                estimated_requests: 0,
            },
            PlanStage {
                stage: Stage::Metadata,
                description: "GET /repos/{owner}/{repo} per uncached repo; drops archived, forks, topic mismatches, stale pushes".into(),
                estimated_requests: profile_requests,
            },
            PlanStage {
                stage: Stage::Activity,
                description: "one GraphQL query per repo without fresh activity (not for Bans repos)".into(),
                estimated_requests: activity_requests,
            },
            PlanStage {
                stage: Stage::Index,
                description: "issue index sync per kept repo (upper bound; the indexer's own TTL may skip it)".into(),
                estimated_requests: index_requests,
            },
            PlanStage {
                stage: Stage::Score,
                description: "local scoring, zero requests".into(),
                estimated_requests: 0,
            },
        ];
        let estimated_requests = stages.iter().map(|s| s.estimated_requests).sum();
        Ok(DiscoverPlan {
            search_path: search_path(&q),
            query: q,
            search_cached,
            known_repos,
            stages,
            estimated_requests,
            reminders,
        })
    }

    fn candidates(&self, query: &CandidateQuery) -> Result<CandidatesReport> {
        local_candidates(&lock(&self.store), query, Utc::now())
    }
}

/// `candidates` over `store` at `now` (local data only, zero requests); also
/// what `status` lists as shortlisted, so both agree.
pub fn local_candidates(
    store: &Store,
    query: &CandidateQuery,
    now: DateTime<Utc>,
) -> Result<CandidatesReport> {
    let caller = query.agent.as_ref();
    let LocalView {
        rows,
        issue_marks,
        claims,
        marks,
        unreadable,
        profiles,
        repo_marks,
        repo_mark_warnings,
    } = local_view(store, &query.repos, caller, now)?;

    let mut report = CandidatesReport {
        candidates: Vec::new(),
        excluded_assigned: 0,
        excluded_marked: 0,
        excluded_repo_skipped: 0,
        excluded_skipped: 0,
        excluded_forbidden_label: 0,
        excluded_claimed: 0,
        reminders: Vec::new(),
        warnings: Vec::new(),
    };
    let mut remind: BTreeMap<String, RepoName> = BTreeMap::new();
    let mut omitted = Omitted::default();
    for indexed in rows {
        if indexed.is_pull_request || !has_all_labels(&indexed.row, &query.labels) {
            continue;
        }
        let repo = indexed.row.issue.repo.clone();
        let profile = profiles.get(&repo.key());
        if profile.is_some_and(|p| p.archived || p.fork) {
            continue;
        }
        // Before `--lang`, so the warning is never filtered away.
        if omitted.check(&repo, &unreadable) {
            continue;
        }
        if let Some(language) = query.language.as_deref() {
            if !language_matches(profile, language) {
                continue;
            }
        }
        if !indexed.row.assignees.is_empty() {
            report.excluded_assigned += 1;
            continue;
        }
        let policy = marks.get(&repo.key());
        if is_bans(policy) && !query.include_marked {
            report.excluded_marked += 1;
            remind.insert(repo.key(), repo);
            continue;
        }
        let repo_mark = repo_marks.get(&repo.key());
        if repo_mark.is_some_and(RepoMark::is_skip) && !query.include_marked {
            report.excluded_repo_skipped += 1;
            continue;
        }
        let forbidden = forbidden_label(&indexed.row, policy);
        if forbidden.is_some() && !query.include_marked {
            report.excluded_forbidden_label += 1;
            remind.insert(repo.key(), repo);
            continue;
        }
        let mark = issue_marks.get(&indexed.row.issue.to_string().to_ascii_lowercase());
        if mark.is_some_and(StoredIssueMark::is_skip) && !query.include_marked {
            report.excluded_skipped += 1;
            continue;
        }
        let claim = claims.get(&indexed.row.issue.to_string().to_ascii_lowercase());
        let mut candidate = make_candidate(indexed, profile, mark, now);
        if !query.triage.is_empty()
            && !candidate
                .triage
                .is_some_and(|triage| query.triage.contains(&triage))
        {
            continue;
        }
        candidate.forbidden_label = forbidden;
        candidate.repo_mark = repo_mark.cloned();
        let shortlisted = candidate
            .mark
            .as_ref()
            .is_some_and(CandidateMark::is_shortlist);
        if query.min_score.is_some_and(|min| candidate.score < min) && !shortlisted {
            continue;
        }
        if let Some(claim) = claim {
            if caller != Some(&claim.agent) && !query.include_claimed {
                report.excluded_claimed += 1;
                continue;
            }
            candidate.claim = Some(CandidateClaim {
                agent: claim.agent.clone(),
                lease_until: claim.lease_until,
                status: claim.status.clone(),
                pr_url: claim.pr_url.clone(),
            });
        }
        report.candidates.push(candidate);
    }
    sort_candidates(&mut report.candidates);
    report
        .candidates
        .truncate(usize::try_from(query.limit.max(1)).unwrap_or(usize::MAX));
    for candidate in &report.candidates {
        let repo = &candidate.issue.issue.repo;
        remind.insert(repo.key(), repo.clone());
    }
    report.reminders = remind
        .values()
        .map(|repo| reminder_for(repo, marks.get(&repo.key()), now))
        .collect();
    report.warnings = omitted.warnings;
    report.warnings.extend(repo_mark_warnings);
    Ok(report)
}
