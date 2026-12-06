//! `claim list|renew|release|submit` (§9, §10). Local only; zero requests.

use super::Context;
use crate::render::Report;
use anyhow::Result;
use clap::Subcommand;
use contrib_scout_core::claims::ClaimService;
use contrib_scout_core::coordinator::SqliteCoordinator;
use contrib_scout_core::issue_marks::issue_reminders;
use contrib_scout_core::models::{Claim, ClaimStatus, ParseError};
use contrib_scout_core::policy::repo_reminder;
use contrib_scout_core::IssueRef;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

#[derive(Subcommand, Debug)]
pub enum ClaimCommand {
    /// List live (active and submitted) claims, or one --status (only yours
    /// when --agent is set, unless --all).
    List {
        /// List every agent's claims even when --agent is set.
        #[arg(long)]
        all: bool,
        /// Only claims in this status: active, submitted, released, or expired
        /// (a lapsed lease counts as expired). Combines with --all / --agent.
        #[arg(long, value_name = "STATUS", value_parser = parse_status)]
        status: Option<ClaimStatus>,
    },
    /// Extend your lease on an issue (requires --agent).
    Renew {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
    },
    /// Release your claim on an issue (requires --agent).
    Release {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
    },
    /// Record the PR you opened for your claimed issue (requires --agent).
    /// The claim becomes `submitted`, its lease restarts, and it keeps
    /// blocking other agents until you release it or the lease lapses.
    Submit {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
        /// The pull request URL (https on github.com, path /owner/repo/pull/N)
        #[arg(long = "pr", value_name = "URL")]
        pr_url: String,
    },
}

/// Strict status parser (unknown values are a usage error).
fn parse_status(input: &str) -> std::result::Result<ClaimStatus, String> {
    input.parse().map_err(|e: ParseError| e.to_string())
}

pub(crate) fn claim_line(claim: &Claim) -> String {
    let mut line = format!(
        "{}  {}  until {}",
        claim.issue,
        claim.agent,
        claim.lease_until.format("%Y-%m-%d %H:%M UTC"),
    );
    if let Some(branch) = &claim.branch {
        line.push_str(&format!("  branch {branch}"));
    }
    if claim.status != ClaimStatus::Active {
        line.push_str(&format!("  {}", claim.status));
    }
    if let Some(pr) = &claim.pr_url {
        line.push_str(&format!("  pr {pr}"));
    }
    line
}

pub fn run(ctx: &mut Context<'_>, command: &ClaimCommand) -> Result<Report> {
    // Renew, release and submit write claims: the agent id is required before anything opens.
    let agent = match command {
        ClaimCommand::List { .. } => None,
        ClaimCommand::Renew { .. } | ClaimCommand::Release { .. } | ClaimCommand::Submit { .. } => {
            Some(ctx.agent()?)
        }
    };
    let config = ctx.config()?;
    let store = ctx.open_store()?.shared();
    let coordinator = Arc::new(SqliteCoordinator::from_config(
        store.clone(),
        ctx.agent_or_anonymous(),
        &config,
    ));
    let claims = ClaimService::new(coordinator, store.clone(), config.claim_lease());
    let mut report = match (command, agent) {
        (ClaimCommand::List { all, status }, _) => {
            let filter = if *all { None } else { ctx.cli.agent.as_ref() };
            let list = match status {
                Some(status) => claims.list_status(filter, status)?,
                None => claims.list(filter)?,
            };
            let human = if list.is_empty() {
                vec![match status {
                    Some(status) => format!("No {status} claims"),
                    None => "No active claims".to_owned(),
                }]
            } else {
                list.iter().map(claim_line).collect()
            };
            let repos: BTreeSet<_> = list.iter().map(|c| c.issue.repo.clone()).collect();
            let mut report = Report::new(serde_json::to_value(&list)?).human(human);
            let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
            for repo in &repos {
                report.meta.remind(repo_reminder(&guard, repo, ctx.now)?);
            }
            report
        }
        (ClaimCommand::Renew { reference }, Some(agent)) => {
            let claim = claims.renew(reference, &agent)?;
            let human = vec![format!("Renewed: {}", claim_line(&claim))];
            let mut report = Report::new(json!({ "claim": claim })).human(human);
            add_issue_reminders(&mut report, &store, reference, ctx)?;
            report
        }
        (ClaimCommand::Release { reference }, Some(agent)) => {
            let released = claims.release(reference, &agent)?;
            let human = vec![if released {
                format!("Released your claim on {reference}")
            } else {
                format!("You held no active claim on {reference}")
            }];
            let mut report = Report::new(json!({
                "issue": reference,
                "agent": agent,
                "released": released,
            }))
            .human(human);
            add_issue_reminders(&mut report, &store, reference, ctx)?;
            report
        }
        (ClaimCommand::Submit { reference, pr_url }, Some(agent)) => {
            let claim = claims.submit(reference, &agent, pr_url)?;
            let human = vec![format!("Submitted: {}", claim_line(&claim))];
            let other_repo = claim
                .pr_url
                .as_deref()
                .and_then(pr_repo)
                .filter(|repo| !repo.eq_ignore_ascii_case(&reference.repo.to_string()));
            let mut report = Report::new(json!({ "claim": claim })).human(human);
            if let Some(repo) = other_repo {
                // A fact, not a refusal: fixes from another repository are legitimate.
                report.meta.warn(format!(
                    "the PR is in {repo}, not in {}, the repository of {reference}; recorded as given (check that this is the PR you meant)",
                    reference.repo
                ));
            }
            add_issue_reminders(&mut report, &store, reference, ctx)?;
            report
        }
        _ => unreachable!("renew, release and submit resolved the agent above"),
    };
    report.meta.as_of = Some(ctx.now);
    Ok(report)
}

/// `owner/repo` of a canonical PR URL (`https://github.com/{owner}/{repo}/pull/{N}`).
fn pr_repo(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.split('/');
    Some(format!("{}/{}", parts.next()?, parts.next()?))
}

fn add_issue_reminders(
    report: &mut Report,
    store: &contrib_scout_core::store::SharedStore,
    reference: &IssueRef,
    ctx: &Context<'_>,
) -> Result<()> {
    let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
    for reminder in issue_reminders(&guard, reference, ctx.now)? {
        report.meta.remind(reminder);
    }
    Ok(())
}
