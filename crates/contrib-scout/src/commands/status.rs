//! `status`: where a resuming agent stands, from local data only (zero
//! requests; never builds the gateway). Reuses the readers behind `claim
//! list`, `gate log`, `policy due`, `issue marks`, `candidates` and `track list`.
//! `next_steps` only restate lease times, gate verdicts and review flags and
//! point to the command to run; they never interpret policy text.

use super::claim::claim_line;
use super::policy::mark_entry;
use super::Context;
use crate::render::Report;
use anyhow::Result;
use clap::Args;
use contrib_scout_core::config::Config;
use contrib_scout_core::discover::{local_candidates, CandidateMark, CandidateQuery, Triage};
use contrib_scout_core::issue_marks::{
    IssueMarkFilter, IssueMarkStatus, IssueVerdict, STATE_NOT_INDEXED,
};
use contrib_scout_core::models::{AgentId, Claim, GateLogEntry, IssueState};
use contrib_scout_core::policy::repo_reminder;
use contrib_scout_core::repo_marks::{unreadable_repo_mark, RepoVerdict};
use contrib_scout_core::store::Store;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Also list other agents' live claims (`other_claims` always counts them).
    #[arg(long)]
    pub all: bool,
}

/// A listed claim with its lease and last-gate summary.
struct Entry<'a> {
    claim: &'a Claim,
    expires_in_secs: i64,
    expiring_soon: bool,
    last_gate: Option<GateLogEntry>,
}

/// The claim holder's newest gate decision on the issue. A row that cannot be
/// read is reported as a warning and shown as `null`, never failing `status`.
fn last_gate(store: &Store, claim: &Claim, warnings: &mut Vec<String>) -> Option<GateLogEntry> {
    store
        .last_gate(&claim.issue, &claim.agent)
        .unwrap_or_else(|error| {
            warnings.push(format!(
                "last gate of {} on {} is unreadable ({error:#}); shown as null, see gate log",
                claim.agent, claim.issue
            ));
            None
        })
}

fn gate_json(entry: &GateLogEntry) -> Value {
    let mut gate = json!({
        "kind": entry.kind,
        "verdict": entry.verdict,
        "reasons": entry.reasons,
        "as_of": entry.as_of,
    });
    if let Some(error) = &entry.error {
        gate["error"] = json!(error);
    }
    gate
}

/// Whole units, rounded down: `3h`, `49m`, `2d`.
fn short_duration(secs: i64) -> String {
    match secs {
        s if s >= 86_400 => format!("{}d", s / 86_400),
        s if s >= 3_600 => format!("{}h", s / 3_600),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn gate_step(claim: &Claim, gate: &GateLogEntry) -> Option<String> {
    let prefix = format!("last gate {} on {}", gate.kind, claim.issue);
    match gate.verdict.as_str() {
        "pass" => None,
        "blocked" if gate.reasons.is_empty() => {
            Some(format!("{prefix} was blocked; details in gate log"))
        }
        "blocked" => {
            let reasons: Vec<&str> = gate.reasons.iter().map(|f| f.reason.as_str()).collect();
            Some(format!(
                "{prefix} was blocked: {}; details in gate log",
                reasons.join(", ")
            ))
        }
        verdict => Some(format!("{prefix} returned {verdict}; details in gate log")),
    }
}

/// Active shortlist marks `status` does not list, by why.
#[derive(Default)]
struct HiddenShortlist {
    /// Indexed, not open (closed, or gone from GitHub).
    closed: u32,
    /// Listable, but claimed by another agent (anyone, without `--agent`).
    claimed: u32,
    /// Not in the local index.
    not_indexed: u32,
    /// Open but hidden by another `candidates` exclusion (assigned, `bans`
    /// repository, forbidden label, archived or forked repository).
    excluded: u32,
}

/// The active shortlist marks `candidates --triage shortlisted --triage
/// changed` lists for `agent` (same source, same exclusions, so the two
/// agree), and a count of the others by why.
fn shortlisted_marks(
    store: &Store,
    agent: Option<&AgentId>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(Vec<IssueMarkStatus>, HiddenShortlist)> {
    let marks = store.issue_mark_statuses(
        &IssueMarkFilter {
            verdict: Some(IssueVerdict::Shortlist),
            repo: None,
            active_at: Some(now),
        },
        now,
    )?;
    // One pass with claimed issues kept: each carries the live claim that
    // `candidates` would hide it for (held by another agent, or by anyone
    // without an agent id), so listed and claimed split without a second pass.
    let query = CandidateQuery {
        limit: u32::MAX,
        agent: agent.cloned(),
        include_claimed: true,
        triage: vec![Triage::Shortlisted, Triage::Changed],
        ..CandidateQuery::default()
    };
    let (mut listed, mut claimed) = (HashSet::new(), HashSet::new());
    for candidate in local_candidates(store, &query, now)?.candidates {
        if !candidate
            .mark
            .as_ref()
            .is_some_and(CandidateMark::is_shortlist)
        {
            continue;
        }
        let key = candidate.issue.issue.to_string().to_ascii_lowercase();
        if candidate
            .claim
            .as_ref()
            .is_some_and(|claim| agent != Some(&claim.agent))
        {
            claimed.insert(key);
        } else {
            listed.insert(key);
        }
    }
    let mut hidden = HiddenShortlist::default();
    let mut kept = Vec::new();
    for status in marks {
        let key = status.mark.issue.to_string().to_ascii_lowercase();
        if listed.contains(&key) {
            kept.push(status);
        } else if claimed.contains(&key) {
            hidden.claimed += 1;
        } else {
            match &status.issue_state {
                IssueState::Open => hidden.excluded += 1,
                IssueState::Unknown(state) if state == STATE_NOT_INDEXED => {
                    hidden.not_indexed += 1;
                }
                _ => hidden.closed += 1,
            }
        }
    }
    Ok((kept, hidden))
}

fn entry_line(entry: &Entry<'_>) -> String {
    let mut line = format!(
        "{}  ends in {}",
        claim_line(entry.claim),
        short_duration(entry.expires_in_secs)
    );
    if entry.expiring_soon {
        line.push_str(" (expiring soon)");
    }
    if let Some(gate) = &entry.last_gate {
        line.push_str(&format!("  last gate {} {}", gate.kind, gate.verdict));
    }
    line
}

pub fn run(ctx: &mut Context<'_>, args: &StatusArgs) -> Result<Report> {
    // A local summary: an invalid config only costs the configured durations.
    let mut warnings = Vec::new();
    let config = ctx.config().unwrap_or_else(|error| {
        warnings.push(format!(
            "configuration unusable ({error:#}); claim_lease and issue_index_ttl use their defaults"
        ));
        Config::default()
    });
    let lease_secs = config.claim_lease().as_secs();
    let store = ctx.open_store()?;
    let agent = ctx.cli.agent.as_ref();
    let now = ctx.now;

    let live = store.claims(None, now)?;
    let is_own = |claim: &Claim| agent.is_none_or(|agent| &claim.agent == agent);
    let other_claims = live.iter().filter(|claim| !is_own(claim)).count();
    let mut entries = Vec::new();
    for claim in live.iter().filter(|claim| args.all || is_own(claim)) {
        let expires_in_secs = (claim.lease_until - now).num_seconds().max(0);
        entries.push(Entry {
            claim,
            expires_in_secs,
            // Under 25% of the configured lease left.
            expiring_soon: u64::try_from(expires_in_secs)
                .unwrap_or_default()
                .saturating_mul(4)
                < lease_secs,
            last_gate: last_gate(&store, claim, &mut warnings),
        });
    }

    let due = store.due_marks(now)?;
    let (shortlisted, hidden) = shortlisted_marks(&store, agent, now)?;
    let tracked = store.tracked_status(now, config.ttls().issue_index)?;
    let (good_repos, unreadable_repo_marks) = store.repo_marks(Some(RepoVerdict::Good))?;

    let mut report = Report::new(Value::Null);
    for warning in warnings {
        report.meta.warn(warning);
    }
    for error in unreadable_repo_marks {
        report.meta.warn(unreadable_repo_mark(error));
        report.meta.partial = true;
    }
    // One policy reminder per repository with a listed claim (own claims,
    // unless --all or no --agent).
    let repos: BTreeSet<_> = entries.iter().map(|e| e.claim.issue.repo.clone()).collect();
    for repo in &repos {
        report.meta.remind(repo_reminder(&store, repo, now)?);
    }

    let mut next_steps: Vec<String> = Vec::new();
    if agent.is_some() {
        let own: Vec<&Entry<'_>> = entries.iter().filter(|e| is_own(e.claim)).collect();
        for entry in &own {
            if entry.expiring_soon {
                next_steps.push(format!(
                    "lease on {} ends in {}: run claim renew",
                    entry.claim.issue,
                    short_duration(entry.expires_in_secs)
                ));
            }
            if let Some(step) = entry
                .last_gate
                .as_ref()
                .and_then(|gate| gate_step(entry.claim, gate))
            {
                next_steps.push(step);
            }
        }
        let own_repos: BTreeSet<_> = own.iter().map(|e| e.claim.issue.repo.clone()).collect();
        for reminder in report
            .meta
            .reminders
            .iter()
            .filter(|r| r.review_due && own_repos.contains(&r.repo))
        {
            let target = reminder
                .target
                .as_ref()
                .map_or_else(|| reminder.repo.to_string(), ToString::to_string);
            let step =
                format!("policy mark on {target} is due for review: re-read it with policy files");
            if !next_steps.contains(&step) {
                next_steps.push(step);
            }
        }
        if hidden.closed > 0 {
            next_steps.push(format!(
                "{} shortlisted issue(s) closed: unmark or re-mark them (issue marks --verdict shortlist shows issue_state)",
                hidden.closed
            ));
        }
    }

    let claims = entries
        .iter()
        .map(|entry| {
            let mut value = serde_json::to_value(entry.claim)?;
            value["expires_in_secs"] = json!(entry.expires_in_secs);
            value["expiring_soon"] = json!(entry.expiring_soon);
            value["last_gate"] = entry.last_gate.as_ref().map_or(Value::Null, gate_json);
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    let policy_due = due
        .iter()
        .map(|mark| mark_entry(mark, now))
        .collect::<Result<Vec<_>>>()?;

    let mut human = vec![match agent {
        Some(agent) => format!("Agent {agent}"),
        None => "No --agent: listing every agent's claims".to_owned(),
    }];
    if entries.is_empty() {
        human.push("No live claims".into());
    } else {
        human.extend(entries.iter().map(entry_line));
    }
    if other_claims > 0 {
        human.push(format!(
            "{other_claims} live claim(s) held by other agents{}",
            if args.all { "" } else { " (--all lists them)" }
        ));
    }
    human.push(format!(
        "{} policy mark(s) due for review, {} shortlisted issue(s), {} tracked repo(s)",
        due.len(),
        shortlisted.len(),
        tracked.len()
    ));
    let not_listed = [
        (hidden.closed, "closed"),
        (hidden.claimed, "claimed by other agents"),
        (hidden.not_indexed, "not indexed"),
        (hidden.excluded, "excluded as in candidates"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, why)| format!("{n} {why}"))
    .collect::<Vec<_>>();
    if !not_listed.is_empty() {
        human.push(format!(
            "Shortlist marks not listed: {}",
            not_listed.join(", ")
        ));
    }
    if !good_repos.is_empty() {
        human.push("Repositories marked good:".into());
        human.extend(
            good_repos
                .iter()
                .map(|mark| format!("  {}", super::repo::mark_line(mark))),
        );
    }
    if !next_steps.is_empty() {
        human.push("Next steps:".into());
        human.extend(next_steps.iter().map(|step| format!("- {step}")));
    }

    report.data = json!({
        "agent": agent,
        "claims": claims,
        "other_claims": other_claims,
        "policy_due": policy_due,
        "shortlisted": shortlisted,
        "shortlisted_hidden": {
            "closed": hidden.closed,
            "claimed": hidden.claimed,
            "not_indexed": hidden.not_indexed,
            "excluded": hidden.excluded,
        },
        "tracked": tracked,
        "good_repos": good_repos
            .iter()
            .map(|mark| json!({
                "repo": mark.repo,
                "note": mark.note,
                "marked_by": mark.marked_by,
                "marked_at": mark.marked_at,
            }))
            .collect::<Vec<_>>(),
        "next_steps": next_steps,
    });
    report.human = human;
    report.meta.as_of = Some(now);
    Ok(report)
}
