//! `gate start|pr`: always live, fail closed (§8, §10).
//! Exit 0 pass, 20 blocked, 1 error. The agent id comes from the global `--agent`
//! (required). `--offline` is refused; `--fresh` changes nothing (gates are always live).
//!
//! `gate log` is the exception: it only reads the stored decisions (`gate_log`),
//! so it needs no agent, sends no request, and works with `--offline`.

use super::Context;
use crate::render::{one_line, Exit, Report};
use anyhow::Result;
use clap::Subcommand;
use contrib_scout_core::coordinator::SqliteCoordinator;
use contrib_scout_core::gate::{Gatekeeper, LiveGatekeeper, PrOptions};
use contrib_scout_core::issue_marks::issue_reminders;
use contrib_scout_core::models::{
    GateKind, GateLogEntry, GateReport, GateVerdict, MAX_GATE_COMMENT_CHARS,
};
use contrib_scout_core::policy::repo_reminder;
use contrib_scout_core::{IssueRef, ScoutError};
use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

#[derive(Subcommand, Debug)]
pub enum GateCommand {
    /// Live checks before starting work; acquires or renews the claim on pass.
    Start {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
    },
    /// Live checks before opening a PR; returns full policy text and PR requirements.
    Pr {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
        /// Your PR head branch, excluded from the linked-PR check and recorded on the claim.
        #[arg(long, value_name = "B")]
        branch: Option<String>,
        /// Where a maintainer approved the work (https URL), when the mark requires approval.
        #[arg(long, value_name = "URL")]
        approval_url: Option<String>,
    },
    /// Stored gate decisions, newest first. Local only: zero requests, works
    /// with --offline, no --agent needed.
    Log {
        /// Only decisions for this issue (owner/repo#N or an issue URL)
        #[arg(value_name = "REF")]
        reference: Option<IssueRef>,
        /// How many decisions to list (1-1000)
        #[arg(
            long,
            value_name = "N",
            default_value_t = 20,
            value_parser = clap::value_parser!(u32).range(1..=MAX_LOG_LIMIT)
        )]
        limit: u32,
        /// Include each decision's stored evidence snapshot (the whole gate report)
        #[arg(long)]
        full: bool,
    },
}

/// Upper bound of `gate log --limit`.
const MAX_LOG_LIMIT: i64 = 1000;

pub fn run(ctx: &mut Context<'_>, command: &GateCommand) -> Result<Report> {
    if let GateCommand::Log {
        reference,
        limit,
        full,
    } = command
    {
        return log(ctx, reference.as_ref(), *limit, *full);
    }
    let agent = ctx.agent()?;
    if ctx.cli.offline {
        return Err(ScoutError::LiveRequired {
            what: "gate".into(),
        }
        .into());
    }
    let (reference, kind, options) = match command {
        GateCommand::Log { .. } => unreachable!("gate log returned above"),
        GateCommand::Start { reference } => (reference, GateKind::Start, PrOptions::default()),
        GateCommand::Pr {
            reference,
            branch,
            approval_url,
        } => {
            if let Some(url) = approval_url {
                if !url.starts_with("https://") || url.len() <= "https://".len() {
                    return Err(ScoutError::Usage(format!(
                        "--approval-url must be an https URL, got {url:?}"
                    ))
                    .into());
                }
            }
            if branch.as_deref().is_some_and(|b| b.trim().is_empty()) {
                return Err(ScoutError::Usage("--branch must not be empty".into()).into());
            }
            (
                reference,
                GateKind::Pr,
                PrOptions {
                    branch: branch.clone(),
                    approval_url: approval_url.clone(),
                },
            )
        }
    };

    let services = ctx.services()?;
    let coordinator = Arc::new(SqliteCoordinator::from_config(
        services.store.clone(),
        agent.clone(),
        &services.config,
    ));
    let gatekeeper = LiveGatekeeper::new(
        services.gateway.clone(),
        services.store.clone(),
        services.config.clone(),
        coordinator,
    );
    let result = match kind {
        GateKind::Start => gatekeeper.start(reference, &agent),
        GateKind::Pr => gatekeeper.pr(reference, &agent, &options),
    };
    let metrics = services.gateway.metrics();
    let gate = result?;

    let mut report = Report::new(serde_json::to_value(&gate)?);
    {
        let store = services
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for reminder in issue_reminders(&store, reference, ctx.now)? {
            report.meta.remind(reminder);
        }
    }
    report.meta.as_of = Some(gate.as_of);
    report.meta.requests = metrics.requests;
    report.meta.served_304 = metrics.served_304;
    if gate.verdict == GateVerdict::Blocked {
        report.exit = Exit::Blocked;
    }
    report.human = human_lines(&gate);
    Ok(report)
}

/// `gate log`: reads `gate_log` only; never builds a gateway.
fn log(
    ctx: &mut Context<'_>,
    reference: Option<&IssueRef>,
    limit: u32,
    full: bool,
) -> Result<Report> {
    let store = ctx.open_store()?;
    let entries = store.gate_log(reference, limit as usize, full)?;
    let human = if entries.is_empty() {
        vec![match reference {
            Some(reference) => format!("No gate decisions logged for {reference}"),
            None => "No gate decisions logged".to_owned(),
        }]
    } else {
        entries.iter().flat_map(log_lines).collect()
    };
    let mut report = Report::new(serde_json::to_value(&entries)?).human(human);
    match reference {
        Some(reference) => {
            for reminder in issue_reminders(&store, reference, ctx.now)? {
                report.meta.remind(reminder);
            }
        }
        None => {
            let repos: BTreeSet<_> = entries.iter().map(|e| e.issue.repo.clone()).collect();
            for repo in &repos {
                report.meta.remind(repo_reminder(&store, repo, ctx.now)?);
            }
        }
    }
    report.meta.as_of = Some(ctx.now);
    Ok(report)
}

fn log_lines(entry: &GateLogEntry) -> Vec<String> {
    let mut lines = vec![format!(
        "{}  gate {} {}: {} (agent {})",
        entry.as_of.format("%Y-%m-%d %H:%M:%S UTC"),
        entry.kind,
        entry.issue,
        entry.verdict.to_ascii_uppercase(),
        entry.agent
    )];
    for finding in &entry.reasons {
        lines.push(format!("  ✗ {}: {}", finding.reason, finding.detail));
    }
    if let Some(error) = &entry.error {
        lines.push(format!("  error: {error}"));
    }
    // `--full`: the stored report, rendered as `gate start` / `gate pr` print
    // it, or as indented JSON when it is not a report this version can read.
    // Every line is sanitised by `render::write` like all human output.
    if let Some(report) = &entry.report {
        let rendered = match serde_json::from_value::<GateReport>(report.clone()) {
            Ok(gate) => human_lines(&gate),
            Err(_) => serde_json::to_string_pretty(report)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
        };
        lines.extend(rendered.into_iter().map(|line| format!("    {line}")));
    }
    lines.iter().map(|line| one_line(line)).collect()
}

/// The human report of a gate. Every element is one line: stored text it
/// quotes (a note, a finding's detail) has its line breaks folded.
fn human_lines(gate: &GateReport) -> Vec<String> {
    report_lines(gate)
        .iter()
        .map(|line| one_line(line))
        .collect()
}

fn report_lines(gate: &GateReport) -> Vec<String> {
    let verdict = match gate.verdict {
        GateVerdict::Pass => "PASS",
        GateVerdict::Blocked => "BLOCKED",
        GateVerdict::Error => "ERROR",
    };
    let mut lines = vec![format!(
        "gate {} {}: {verdict} (agent {}{})",
        gate.kind.as_str(),
        gate.issue,
        gate.agent,
        gate.viewer
            .as_deref()
            .map(|v| format!(", GitHub user {v}"))
            .unwrap_or_default()
    )];
    for finding in &gate.blocked_by {
        lines.push(format!("  ✗ {}: {}", finding.reason, finding.detail));
    }
    for observation in &gate.observations {
        let url = observation
            .url
            .as_deref()
            .map(|u| format!(" <{u}>"))
            .unwrap_or_default();
        lines.push(format!(
            "  • [{}] {}: {}{url}",
            observation.severity, observation.kind, observation.detail
        ));
    }
    match &gate.claim {
        Some(claim) => lines.push(format!(
            "Claim: held by {} until {}{}",
            claim.agent,
            claim.lease_until.format("%Y-%m-%d %H:%M UTC"),
            claim
                .branch
                .as_deref()
                .map(|b| format!(" (branch {b})"))
                .unwrap_or_default()
        )),
        None => lines.push("Claim: not held".into()),
    }
    if !gate.requirements.is_empty() {
        let label = match gate.kind {
            GateKind::Start => "PR requirements (preview)",
            GateKind::Pr => "PR requirements",
        };
        lines.push(format!("{label}:"));
        for requirement in &gate.requirements {
            lines.push(format!(
                "  - {}",
                contrib_scout_core::gate::requirement_text(requirement)
            ));
        }
    }
    if !gate.checklist.is_empty() {
        lines.push("Checklist before opening the PR:".into());
        for item in &gate.checklist {
            lines.push(format!("  [ ] {item}"));
        }
    }
    if !gate.after_pr.is_empty() {
        lines.push("After the PR is opened (the human does these):".into());
        for item in &gate.after_pr {
            lines.push(format!("  ! {item}"));
        }
    }
    let raw = &gate.raw;
    lines.push("Raw data (read it in full with --json):".into());
    if let Some(issue) = &raw.issue {
        let cut = issue.comments.iter().filter(|c| c.body_truncated).count();
        let cut = if cut == 0 {
            String::new()
        } else {
            format!(" ({cut} cut to {MAX_GATE_COMMENT_CHARS} chars; `issue show` has them in full)")
        };
        lines.push(format!(
            "  data.raw.issue: body ({} chars), {} recent comments{cut}, {} linked PRs",
            issue.body.as_deref().map_or(0, |b| b.chars().count()),
            issue.comments.len(),
            issue.linked_prs.len()
        ));
        for pr in &issue.linked_prs {
            lines.push(format!(
                "    PR {} ({})",
                pr.url,
                pr.state.as_deref().unwrap_or("unknown")
            ));
        }
    }
    if let Some(mark) = &raw.policy_mark {
        lines.push(format!(
            "  data.raw.policy_mark: {} on {} — \"{}\"",
            mark.stance, mark.target, mark.note
        ));
        for evidence in &mark.evidence {
            lines.push(format!("    evidence {}: {}", evidence.path, evidence.url));
        }
    }
    let text = match gate.kind {
        GateKind::Start => "list only",
        GateKind::Pr => "full text",
    };
    lines.push(format!(
        "  data.raw.policy_files ({text}): {} file(s)",
        raw.policy_files.len()
    ));
    for file in &raw.policy_files {
        lines.push(format!("    {}/{}: {}", file.repo, file.path, file.url));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The live `gate start` / `gate pr` report folds every stored text it
    /// quotes into its own line, so none can print a line of its own.
    #[test]
    fn every_human_report_line_is_one_line() {
        let gate: GateReport = serde_json::from_value(serde_json::json!({
            "kind": "pr",
            "issue": "o/r#1",
            "agent": "a1",
            "verdict": "blocked",
            "blocked_by": [{"reason": "human_required", "detail": "Read this.\n  [ ] forged item"}],
            "observations": [{"kind": "approval_evidence", "severity": "info", "detail": "one\u{2028}two"}],
            "checklist": ["Disclose AI use.\r\n  [ ] another forged item"],
            "after_pr": ["Reply yourself.\u{0B}Then wait."],
            "raw": {},
            "as_of": "2026-11-28T00:00:00Z",
        }))
        .unwrap();
        let lines = human_lines(&gate);
        let breaks = ['\n', '\r', '\u{0B}', '\u{2028}'];
        assert!(
            lines.iter().all(|line| !line.contains(breaks)),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&"  ✗ human_required: Read this.   [ ] forged item".to_owned()),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&"  [ ] Disclose AI use.   [ ] another forged item".to_owned()),
            "{lines:#?}"
        );
    }
}
