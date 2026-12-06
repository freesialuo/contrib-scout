//! `issue show|mark|unmark|marks` (§5b, §10). Step 5 owns this file.

use super::discover::{candidate_line, copy_metrics};
use super::Context;
use crate::render::{one_line, Report};
use anyhow::Result;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use clap::Subcommand;
use contrib_scout_core::config::parse_duration;
use contrib_scout_core::discover::{is_unreadable_row, InboxQuery, Pipeline};
use contrib_scout_core::error::LineError;
use contrib_scout_core::index::GitHubIndexer;
use contrib_scout_core::issue_marks::{
    issue_reminders, prepare_mark, IssueMark, IssueMarkAction, IssueMarkEvent, IssueMarkFilter,
    IssueMarkStatus, IssueVerdict, MarkGuard, NewIssueMark, PreviousMark, SkipReason,
};
use contrib_scout_core::models::{AgentId, Claim, ClaimRecord, GateLogEntry, IssueDetail};
use contrib_scout_core::policy::reminder_for;
use contrib_scout_core::store::Store;
use contrib_scout_core::{IssueRef, RepoName, ScoutError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

#[derive(Subcommand, Debug)]
pub enum IssueCommand {
    /// Issue body, recent comments, and linked PRs, with issue-mark and policy reminders,
    /// plus the local claim and issue-mark history (use --fresh to ignore the TTL).
    Show {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
    },
    /// Record your verdict on an issue so later agents need not re-read it (local only).
    /// With --from, record a whole triage pass at once; a batch never replaces another
    /// agent's live mark it cannot have seen (see --if-unchanged-since).
    Mark {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF", required_unless_present = "from")]
        reference: Option<IssueRef>,
        /// skip (do not consider) or shortlist (worth doing)
        #[arg(long, required_unless_present = "from")]
        verdict: Option<IssueVerdict>,
        /// Required for skip: too_large, unclear, needs_special_env, out_of_scope,
        /// duplicate, maintainer_unresponsive, already_addressed, other
        #[arg(long)]
        reason: Option<SkipReason>,
        /// One sentence shown verbatim in reminders.
        #[arg(long, required_unless_present = "from")]
        note: Option<String>,
        /// Expiry: a date (YYYY-MM-DD), an RFC 3339 time, or a duration such as 30d.
        /// Default: never expires.
        #[arg(long, value_name = "D")]
        until: Option<String>,
        /// Read many marks as NDJSON from FILE (or stdin with -), one object per
        /// line: {"ref", "verdict", "reason"?, "note", "until"?}. All or nothing:
        /// any invalid line writes no mark.
        #[arg(
            long,
            value_name = "FILE|-",
            conflicts_with_all = ["reference", "verdict", "reason", "note", "until"]
        )]
        from: Option<PathBuf>,
        /// With --from: the time you read the issues (the inbox's meta.as_of, RFC 3339).
        /// Another agent's live mark is then kept only if marked at or after one second
        /// before it (marks are stored in whole seconds); without this flag every live
        /// mark by another agent is kept. Kept lines are listed in data.kept.
        #[arg(long, value_name = "RFC3339", requires = "from", value_parser = parse_rfc3339)]
        if_unchanged_since: Option<DateTime<Utc>>,
    },
    /// Remove an issue mark.
    Unmark {
        /// owner/repo#N or an issue URL
        #[arg(value_name = "REF")]
        reference: IssueRef,
    },
    /// List issue marks (expired ones included, flagged inactive).
    Marks {
        /// Only this verdict.
        #[arg(long)]
        verdict: Option<IssueVerdict>,
        /// Only this repository.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<RepoName>,
        /// Only marks that have not expired.
        #[arg(long)]
        active: bool,
        /// Only marks whose issue changed in the local index since it was marked
        /// (`changed_since_mark: true`).
        #[arg(long)]
        changed: bool,
    },
    /// What nobody has triaged yet (open indexed issues with no live mark) and
    /// marked issues that changed since; local only, zero requests.
    Inbox {
        /// Only this repository (repeatable).
        #[arg(long = "repo", value_name = "OWNER/REPO")]
        repos: Vec<RepoName>,
        /// Maximum issues listed in each of new and changed (counts are not capped).
        #[arg(long, value_name = "N", default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
        /// Order new and changed by a hash of your agent id and the issue instead of
        /// newest first, so agents reading the same inbox start on different issues
        /// (needs --agent).
        #[arg(long)]
        spread: bool,
        /// Only repositories whose primary language is L (case-insensitive).
        #[arg(long, value_name = "L")]
        lang: Option<String>,
    },
}

pub fn run(ctx: &mut Context<'_>, command: &IssueCommand) -> Result<Report> {
    match command {
        IssueCommand::Show { reference } => show(ctx, reference),
        IssueCommand::Mark {
            from: Some(from),
            if_unchanged_since,
            ..
        } => mark_batch(ctx, from, *if_unchanged_since),
        IssueCommand::Mark {
            reference: Some(reference),
            verdict: Some(verdict),
            reason,
            note: Some(note),
            until,
            from: None,
            if_unchanged_since: None,
        } => {
            let expires_at = until
                .as_deref()
                .map(|until| parse_until(until, ctx.now))
                .transpose()?;
            let new = NewIssueMark {
                issue: reference.clone(),
                verdict: *verdict,
                reason: reason.clone(),
                note: note.clone(),
                expires_at,
            };
            mark(ctx, new)
        }
        IssueCommand::Mark { .. } => Err(ScoutError::Usage(
            "issue mark needs REF, --verdict and --note, or --from".into(),
        )
        .into()),
        IssueCommand::Unmark { reference } => unmark(ctx, reference),
        IssueCommand::Marks {
            verdict,
            repo,
            active,
            changed,
        } => marks(ctx, *verdict, repo.as_ref(), *active, *changed),
        IssueCommand::Inbox {
            repos,
            limit,
            spread,
            lang,
        } => inbox(ctx, repos, *limit, *spread, lang.as_deref()),
    }
}

/// `--if-unchanged-since`: an RFC 3339 time.
fn parse_rfc3339(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value.trim())
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| format!("expected an RFC 3339 time such as 2026-12-01T10:00:00Z: {error}"))
}

/// `--until`: `YYYY-MM-DD` (midnight UTC), RFC 3339, or a duration from now.
fn parse_until(value: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let value = value.trim();
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists")
            .and_utc());
    }
    if let Ok(time) = DateTime::parse_from_rfc3339(value) {
        return Ok(time.with_timezone(&Utc));
    }
    let duration = parse_duration(value).map_err(|_| {
        ScoutError::Usage(format!(
            "invalid --until {value:?}; expected YYYY-MM-DD, an RFC 3339 time, or a duration like 30d"
        ))
    })?;
    TimeDelta::from_std(duration)
        .ok()
        .and_then(|delta| now.checked_add_signed(delta))
        .ok_or_else(|| ScoutError::Usage("--until is too far in the future".into()).into())
}

fn add_reminders(
    report: &mut Report,
    store: &Store,
    issue: &IssueRef,
    now: DateTime<Utc>,
) -> Result<()> {
    for reminder in issue_reminders(store, issue, now)? {
        report.meta.remind(reminder);
    }
    Ok(())
}

/// [`add_reminders`] after a committed write: a reminder that cannot be read
/// (say, an unreadable policy mark) is a warning, never an error, so the
/// caller still gets what was written.
fn add_reminders_after_write(
    report: &mut Report,
    store: &Store,
    issue: &IssueRef,
    now: DateTime<Utc>,
) {
    if let Err(error) = add_reminders(report, store, issue, now) {
        report.meta.warn(format!(
            "the reminders for {issue} cannot be read ({error:#}); the write itself succeeded"
        ));
        report.meta.partial = true;
    }
}

/// `"1 line"` or `"N lines"`, with `it` or `them` to match.
fn lines_not_written(n: usize) -> (String, &'static str) {
    if n == 1 {
        ("1 line not written".to_owned(), "it")
    } else {
        (format!("{n} lines not written"), "them")
    }
}

fn show(ctx: &mut Context<'_>, reference: &IssueRef) -> Result<Report> {
    let services = ctx.services()?;
    let indexer = GitHubIndexer::new(
        services.gateway.clone(),
        services.store.clone(),
        services.config.clone(),
    );
    let fetched = indexer.fetch_issue(reference, ctx.freshness());
    let metrics = services.gateway.metrics();
    let fetched = fetched?;
    let store = services
        .store
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let status = store.issue_mark_status(reference, ctx.now)?;
    let local = LocalContext::read(&store, reference, ctx.cli.agent.as_ref(), ctx.now)?;
    let mut report = Report::new(json!({
        "issue": fetched.detail,
        "issue_mark": status,
        "claim": local.claim,
        "previous_claim": local.previous_claim,
        "claim_history": local.claim_history,
        "last_gate": local.last_gate.as_ref().map(gate_json),
        "issue_mark_history": local.history,
    }));
    add_reminders(&mut report, &store, reference, ctx.now)?;
    report.meta.as_of = Some(fetched.as_of);
    report.meta.requests = metrics.requests;
    report.meta.served_304 = metrics.served_304;
    for warning in &fetched.warnings {
        report.meta.warn(warning.clone());
    }
    report.meta.partial |= !fetched.warnings.is_empty();
    for warning in &local.warnings {
        report.meta.warn(warning.clone());
    }
    report.human = show_lines(&fetched.detail, status.as_ref(), &local);
    Ok(report)
}

/// The most `issue_mark_history` events `issue show` returns (the newest ones).
const SHOWN_HISTORY: usize = 20;

/// The most `claim_history` entries `issue show` returns (the newest ones).
const SHOWN_CLAIMS: usize = 10;

/// `data.last_gate`: `{agent, kind, verdict, reasons, as_of, error?}`.
fn gate_json(entry: &GateLogEntry) -> serde_json::Value {
    let mut gate = json!({
        "agent": entry.agent,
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

/// A live claim as `issue show` reports it.
#[derive(Serialize)]
struct ShownClaim {
    #[serde(flatten)]
    claim: Claim,
    /// The claim is held by `--agent` (false without an agent id).
    held_by_you: bool,
}

/// What the local store knows about who works on the issue and what other
/// agents concluded; read without any request.
struct LocalContext {
    claim: Option<ShownClaim>,
    /// The latest non-live (normally released or expired) claim, when none is live.
    previous_claim: Option<Claim>,
    /// The last [`SHOWN_CLAIMS`] claims on the issue (live or not), oldest first.
    claim_history: Vec<ClaimRecord>,
    /// The newest `gate_log` row on the issue, by any agent.
    last_gate: Option<GateLogEntry>,
    /// The last [`SHOWN_HISTORY`] issue-mark events, oldest first.
    history: Vec<IssueMarkEvent>,
    /// Every readable stored event, shown or not (human output only).
    history_total: usize,
    /// One `meta.warnings` entry per history row that could not be read.
    warnings: Vec<String>,
}

impl LocalContext {
    fn read(
        store: &Store,
        issue: &IssueRef,
        agent: Option<&AgentId>,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let claim = store.active_claim(issue, now)?.map(|claim| ShownClaim {
            held_by_you: agent.is_some_and(|agent| *agent == claim.agent),
            claim,
        });
        let previous_claim = if claim.is_none() {
            store
                .latest_claim(issue, now)?
                .filter(|claim| !claim.status.is_live())
        } else {
            None
        };
        let claim_history = store.claim_history(issue, now, SHOWN_CLAIMS)?;
        // Extra context: a row this version cannot read (say, a verdict
        // written by a newer one) is left out with a warning, never an error.
        let (mut history, skipped) = store.issue_mark_history_tolerant(issue)?;
        let history_total = history.len();
        history.drain(..history_total.saturating_sub(SHOWN_HISTORY));
        let mut warnings: Vec<String> = skipped
            .into_iter()
            .map(|error| {
                format!(
                    "left an unreadable issue mark history event out of issue_mark_history \
                     (possibly written by a newer contrib-scout): {error}"
                )
            })
            .collect();
        let last_gate = store.latest_gate(issue).unwrap_or_else(|error| {
            warnings.push(format!(
                "the last gate on {issue} is unreadable ({error:#}); shown as null, see gate log"
            ));
            None
        });
        Ok(Self {
            claim,
            previous_claim,
            claim_history,
            last_gate,
            history,
            history_total,
            warnings,
        })
    }

    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(match &self.claim {
            None => "Claim: none".to_owned(),
            Some(shown) => {
                let mut line = format!("Claim: {}", claim_summary(&shown.claim));
                if shown.held_by_you {
                    line.push_str(" (you)");
                }
                line
            }
        });
        if let Some(previous) = &self.previous_claim {
            lines.push(format!("Previous claim: {}", claim_summary(previous)));
        }
        // The newest claim is the one shown above (live or previous).
        if let Some((_, earlier)) = self.claim_history.split_last() {
            if !earlier.is_empty() {
                lines.push("Earlier claims (oldest first):".into());
                for record in earlier {
                    let mut line = format!("  {}", claim_summary(&record.claim));
                    if let Some(at) = record.released_at {
                        line.push_str(&format!(", released {}", at.format("%Y-%m-%d %H:%M UTC")));
                    }
                    lines.push(line);
                }
            }
        }
        if let Some(gate) = &self.last_gate {
            let mut line = format!(
                "Last gate: {} {} by {} at {}",
                gate.kind,
                gate.verdict,
                gate.agent,
                gate.as_of.format("%Y-%m-%d %H:%M UTC")
            );
            if !gate.reasons.is_empty() {
                let reasons: Vec<String> =
                    gate.reasons.iter().map(|f| f.reason.to_string()).collect();
                line.push_str(&format!(" ({})", reasons.join(", ")));
            }
            lines.push(line);
        }
        if let Some(last) = self.history.last() {
            let mut line = format!(
                "Mark history: {} event(s); last: {} by {} at {}",
                self.history_total,
                last.action.as_str(),
                last.agent,
                last.at.format("%Y-%m-%d %H:%M UTC")
            );
            if let Some(mark) = &last.mark {
                let what = match last.action {
                    IssueMarkAction::Mark => "",
                    IssueMarkAction::Unmark => "removed ",
                };
                line.push_str(&format!(" ({what}{}", mark.verdict));
                if let Some(reason) = &mark.reason {
                    line.push_str(&format!(", {reason}"));
                }
                line.push_str(&format!(": \"{}\")", one_line(&mark.note)));
            }
            lines.push(line);
        }
        lines
    }
}

/// `agent (status) until <lease>[, branch B][, PR URL]`.
fn claim_summary(claim: &Claim) -> String {
    let mut line = format!(
        "{} ({}) until {}",
        claim.agent,
        claim.status,
        claim.lease_until.format("%Y-%m-%d %H:%M UTC")
    );
    if let Some(branch) = &claim.branch {
        line.push_str(&format!(", branch {branch}"));
    }
    if let Some(pr_url) = &claim.pr_url {
        line.push_str(&format!(", PR {pr_url}"));
    }
    line
}

fn show_lines(
    detail: &IssueDetail,
    status: Option<&IssueMarkStatus>,
    local: &LocalContext,
) -> Vec<String> {
    let row = &detail.row;
    let mut lines = vec![
        format!("{} [{}] {}", row.issue, row.state, row.title),
        row.issue.html_url(),
    ];
    if detail.is_pull_request {
        lines.push(format!(
            "Note: {} is a pull request, not an issue; gates refuse it.",
            row.issue
        ));
    }
    if let Some(author) = &detail.author {
        lines.push(format!("Author: {author}"));
    }
    if !row.labels.is_empty() {
        lines.push(format!("Labels: {}", row.labels.join(", ")));
    }
    lines.push(format!(
        "Assignees: {}",
        if row.assignees.is_empty() {
            "none".to_owned()
        } else {
            row.assignees.join(", ")
        }
    ));
    lines.push(format!(
        "Updated: {}  Comments: {}",
        row.updated_at.format("%Y-%m-%d %H:%M UTC"),
        row.comments
    ));
    if detail.linked_prs.is_empty() {
        lines.push("Linked PRs: none".into());
    } else {
        lines.push("Linked PRs:".into());
        for pr in &detail.linked_prs {
            lines.push(format!(
                "  {} ({}, {}{})",
                pr.url,
                pr.event,
                pr.state.as_deref().unwrap_or("unknown"),
                pr.author
                    .as_deref()
                    .map(|a| format!(", by {a}"))
                    .unwrap_or_default()
            ));
        }
    }
    if let Some(status) = status {
        if status.changed_since_mark == Some(true) {
            lines.push(
                "Note: the issue changed since it was marked; re-read before relying on the mark."
                    .into(),
            );
        }
    }
    lines.extend(local.lines());
    lines.push(String::new());
    lines.push(
        detail
            .body
            .clone()
            .unwrap_or_else(|| "(no description)".into()),
    );
    if !detail.comments.is_empty() {
        lines.push(String::new());
        lines.push(format!("Last {} comment(s):", detail.comments.len()));
        for comment in &detail.comments {
            lines.push(format!(
                "--- {} at {} ({})",
                comment.author.as_deref().unwrap_or("ghost"),
                comment.created_at.format("%Y-%m-%d %H:%M UTC"),
                comment.url
            ));
            lines.push(comment.body.clone());
        }
    }
    lines
}

fn mark(ctx: &mut Context<'_>, new: NewIssueMark) -> Result<Report> {
    let agent = ctx.agent()?;
    let mut store = ctx.open_store()?;
    let issue = new.issue.clone();
    let prepared = prepare_mark(&store, new, &agent, ctx.now)?;
    // A single mark always overwrites (the deliberate "I disagree" path),
    // and says what it replaced. `marked_at` is the commit time.
    let write = store
        .put_issue_marks_guarded(
            std::slice::from_ref(&prepared),
            MarkGuard::Overwrite,
            Utc::now,
        )?
        .pop()
        .expect("one write per mark");
    let (mark, replaced) = (write.mark, write.previous);
    let mut warnings = Vec::new();
    let status = store
        .issue_mark_status(&issue, ctx.now)
        .unwrap_or_else(|error| {
            warnings.push(format!(
                "the mark on {issue} was written, but its status cannot be read ({error:#})"
            ));
            None
        });
    let mut line = format!("Marked {} {}", mark.issue, mark.verdict);
    if let Some(reason) = &mark.reason {
        line.push_str(&format!(" ({reason})"));
    }
    line.push_str(&format!(": {}", one_line(&mark.note)));
    if let Some(expires_at) = mark.expires_at {
        line.push_str(&format!(
            " (until {})",
            expires_at.format("%Y-%m-%d %H:%M UTC")
        ));
    }
    let mut lines = vec![line];
    if mark.seen_updated_at.is_none() {
        lines.push(
            "The issue is not in the local index; no snapshot was taken (run `contrib-scout sync` to index it)."
                .into(),
        );
    }
    let mut report = Report::new(json!({ "mark": mark, "status": status, "replaced": replaced }));
    if let Some(previous) = replaced.as_ref().filter(|p| p.is_live_by_other(&agent)) {
        // Printed once, as `Warning:` on stderr in human output.
        report.meta.warn(format!(
            "replaced the live mark {} by {} on {issue} (marked {}); \
             it stays in the issue's mark history (`contrib-scout issue show {issue}`)",
            previous_summary(previous),
            previous.marked_by,
            previous.marked_at.format("%Y-%m-%d %H:%M UTC"),
        ));
    }
    for warning in warnings {
        report.meta.warn(warning);
        report.meta.partial = true;
    }
    add_reminders_after_write(&mut report, &store, &issue, ctx.now);
    report.human = lines;
    Ok(report)
}

/// `skip (too_large): "<note>"` for a replaced or kept mark.
fn previous_summary(previous: &PreviousMark) -> String {
    let mut text = previous.verdict.clone();
    if let Some(reason) = &previous.reason {
        text.push_str(&format!(" ({reason})"));
    }
    text.push_str(&format!(": \"{}\"", one_line(&previous.note)));
    text
}

/// One `issue mark --from` NDJSON line; every field is checked as the
/// matching `issue mark` argument is.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkLine {
    #[serde(rename = "ref")]
    reference: String,
    verdict: String,
    #[serde(default)]
    reason: Option<String>,
    note: String,
    #[serde(default)]
    until: Option<String>,
}

/// `issue mark --from`: validates and snapshots every line exactly as a
/// single `issue mark` would, then writes the marks (one history row each)
/// in one transaction. Any invalid line fails the whole batch with
/// `details.lines` and writes nothing. A line whose issue carries a live mark
/// by another agent that the writer cannot have seen ([`MarkGuard::KeepOthers`]:
/// any such mark, or with `--if-unchanged-since T` one marked at or after
/// one second before T)
/// is not written and is listed in `data.kept`. Zero requests.
fn mark_batch(
    ctx: &mut Context<'_>,
    from: &Path,
    unchanged_since: Option<DateTime<Utc>>,
) -> Result<Report> {
    let agent = ctx.agent()?;
    let input = read_from(from)?;
    let mut store = ctx.open_store()?;
    let mut marks: Vec<(usize, IssueMark)> = Vec::new();
    let mut errors = Vec::new();
    let mut seen = std::collections::HashMap::new();
    for (index, text) in input.lines().enumerate() {
        let line = index + 1;
        if text.trim().is_empty() {
            continue;
        }
        let mark = parse_mark_line(text, ctx.now).and_then(|new| {
            // The store keys marks on `issue_ref COLLATE NOCASE` (ASCII), so
            // `O/R#2` and `o/r#2` are the same mark.
            match seen.insert(new.issue.to_string().to_ascii_lowercase(), line) {
                Some(first) => Err(ScoutError::Usage(format!(
                    "{} is already marked on line {first}",
                    new.issue
                ))
                .into()),
                None => prepare_mark(&store, new, &agent, ctx.now),
            }
        });
        match mark {
            Ok(mark) => marks.push((line, mark)),
            Err(error) if is_usage(&error) => errors.push(LineError {
                line,
                error: format!("{error:#}"),
            }),
            Err(error) => return Err(error),
        }
    }
    if !errors.is_empty() {
        let listed: Vec<String> = errors
            .iter()
            .map(|e| format!("line {}: {}", e.line, e.error))
            .collect();
        return Err(ScoutError::InvalidLines {
            message: format!(
                "{} invalid --from line(s); no mark was written ({})",
                errors.len(),
                listed.join("; ")
            ),
            lines: errors,
        }
        .into());
    }
    if marks.is_empty() {
        return Err(ScoutError::Usage("--from has no marks (no non-empty lines)".into()).into());
    }
    let (line_numbers, prepared): (Vec<usize>, Vec<IssueMark>) = marks.into_iter().unzip();
    // `marked_at` is stamped under the write lock (the commit time), so a
    // mark never looks older than a read it was committed after.
    let writes = store.put_issue_marks_guarded(
        &prepared,
        MarkGuard::KeepOthers { unchanged_since },
        Utc::now,
    )?;
    let mut marks: Vec<IssueMark> = Vec::new();
    let mut kept = Vec::new();
    let mut replaced = Vec::new();
    for (line, write) in line_numbers.iter().zip(writes) {
        let issue = write.mark.issue.clone();
        match (write.written, write.previous) {
            (true, previous) => {
                marks.push(write.mark);
                if let Some(previous) = previous {
                    replaced.push(json!({ "issue": issue, "previous": previous }));
                }
            }
            (false, Some(existing)) => {
                kept.push(json!({ "line": line, "issue": issue, "existing": existing }));
            }
            (false, None) => unreachable!("a mark with nothing stored is always written"),
        }
    }

    let skip = marks
        .iter()
        .filter(|mark| mark.verdict == IssueVerdict::Skip)
        .count();
    let mut lines = vec![format!(
        "Marked {} issues ({skip} skip, {} shortlist)",
        marks.len(),
        marks.len() - skip
    )];
    let unindexed = marks
        .iter()
        .filter(|mark| mark.seen_updated_at.is_none())
        .count();
    if unindexed > 0 {
        lines.push(format!(
            "{unindexed} of them are not in the local index; no snapshot was taken (run `contrib-scout sync` to index them)."
        ));
    }
    let mut report = Report::new(json!({
        "written": marks.len(),
        "marks": marks,
        "kept": kept,
        "replaced": replaced,
    }))
    .records("marks");
    if !kept.is_empty() {
        // Printed once, as `Warning:` on stderr in human output.
        let (not_written, them) = lines_not_written(kept.len());
        report.meta.warn(match unchanged_since {
            Some(_) => {
                format!("{not_written}: another agent marked {them} after your read; see data.kept")
            }
            None => format!(
                "{not_written}: another agent holds a live mark on {them}; see data.kept \
                 (pass --if-unchanged-since with the inbox's meta.as_of to replace marks you saw)"
            ),
        });
    }
    // One reminder per repository, compared case-insensitively as the store does.
    let repos: std::collections::BTreeMap<String, &RepoName> = prepared
        .iter()
        .map(|mark| {
            (
                mark.issue.repo.to_string().to_ascii_lowercase(),
                &mark.issue.repo,
            )
        })
        .collect();
    // The marks are committed: an unreadable policy mark only costs its reminder.
    for repo in repos.into_values() {
        match store.effective_mark(repo) {
            Ok(policy) => report
                .meta
                .remind(reminder_for(repo, policy.as_ref(), ctx.now)),
            Err(error) => {
                report.meta.warn(format!(
                    "no policy reminder for {repo}: its policy mark cannot be read ({error:#}); \
                     the marks were written"
                ));
                report.meta.partial = true;
            }
        }
    }
    report.human = lines;
    Ok(report)
}

/// The whole `--from` input: a file, or stdin for `-`.
fn read_from(from: &Path) -> Result<String> {
    let mut input = String::new();
    let read = if from == Path::new("-") {
        std::io::stdin().read_to_string(&mut input).map(|_| ())
    } else {
        std::fs::read_to_string(from).map(|text| input = text)
    };
    read.map_err(|error| {
        ScoutError::Usage(format!("cannot read --from {}: {error}", from.display()))
    })?;
    Ok(input)
}

/// One NDJSON line as the [`NewIssueMark`] the single-mark flags would build.
fn parse_mark_line(text: &str, now: DateTime<Utc>) -> Result<NewIssueMark> {
    let line: MarkLine = serde_json::from_str(text)
        .map_err(|error| ScoutError::Usage(format!("not a mark object: {error}")))?;
    Ok(NewIssueMark {
        issue: line.reference.parse()?,
        verdict: line.verdict.parse()?,
        reason: line.reason.as_deref().map(str::parse).transpose()?,
        note: line.note,
        expires_at: line
            .until
            .as_deref()
            .map(|until| parse_until(until, now))
            .transpose()?,
    })
}

/// A caller mistake (exit 2: a usage or parse error) rather than a failure.
fn is_usage(error: &anyhow::Error) -> bool {
    contrib_scout_core::envelope::ErrorInfo::from_error(error).exit_code == 2
}

fn unmark(ctx: &mut Context<'_>, issue: &IssueRef) -> Result<Report> {
    let agent = ctx.agent()?;
    let mut store = ctx.open_store()?;
    let removed = store.delete_issue_mark(issue, &agent, ctx.now)?;
    let line = match &removed {
        Some(mark) => format!("Removed the {} mark on {issue}", mark.verdict),
        None => format!("{issue} had no mark"),
    };
    let mut report = Report::new(json!({
        "issue": issue,
        "removed": removed.is_some(),
        "mark": removed,
    }));
    add_reminders_after_write(&mut report, &store, issue, ctx.now);
    report.human = vec![line];
    Ok(report)
}

fn marks(
    ctx: &mut Context<'_>,
    verdict: Option<IssueVerdict>,
    repo: Option<&RepoName>,
    active: bool,
    changed: bool,
) -> Result<Report> {
    let store = ctx.open_store()?;
    let filter = IssueMarkFilter {
        verdict,
        repo: repo.cloned(),
        active_at: active.then_some(ctx.now),
    };
    // A row this version cannot read (say, a verdict written by a newer
    // one) is left out with a warning instead of failing the whole list.
    let (mut statuses, skipped) = store.issue_mark_statuses_tolerant(&filter, ctx.now)?;
    if changed {
        statuses.retain(|status| status.changed_since_mark == Some(true));
    }
    let mut report = Report::new(serde_json::to_value(&statuses)?);
    for error in &skipped {
        report.meta.warn(format!(
            "left an unreadable issue mark out (possibly written by a newer contrib-scout): {error}"
        ));
    }
    report.meta.partial |= !skipped.is_empty();
    let repos: BTreeSet<&RepoName> = statuses
        .iter()
        .map(|status| &status.mark.issue.repo)
        .chain(repo)
        .collect();
    for repo in repos {
        match store.effective_mark(repo) {
            Ok(mark) => report
                .meta
                .remind(reminder_for(repo, mark.as_ref(), ctx.now)),
            // Never shown as unmarked: no reminder, and a warning instead.
            Err(error) if is_unreadable_row(&error) => {
                report.meta.warn(format!(
                    "no policy reminder for {repo}: its policy mark cannot be read ({error:#})"
                ));
                report.meta.partial = true;
            }
            Err(error) => return Err(error),
        }
    }
    report.human = if statuses.is_empty() {
        vec!["No issue marks.".into()]
    } else {
        statuses.iter().map(mark_line).collect()
    };
    Ok(report)
}

fn inbox(
    ctx: &mut Context<'_>,
    repos: &[RepoName],
    limit: u32,
    spread: bool,
    lang: Option<&str>,
) -> Result<Report> {
    let services = ctx.services()?;
    let pipeline = Pipeline::new(
        services.gateway.clone(),
        services.store.clone(),
        services.config.clone(),
    );
    let result = pipeline.inbox(&InboxQuery {
        repos: repos.to_vec(),
        limit,
        agent: ctx.cli.agent.clone(),
        spread,
        language: lang.map(str::to_owned),
    })?;

    let counts = result.counts;
    let mut human = vec![format!("New (not triaged): {}", counts.new)];
    human.extend(result.new.iter().map(candidate_line));
    if (counts.new as usize) > result.new.len() {
        human.push(format!(
            "  ... {} more (raise --limit)",
            counts.new as usize - result.new.len()
        ));
    }
    human.push(format!("Changed since marked: {}", counts.changed));
    human.extend(result.changed.iter().map(candidate_line));
    if (counts.changed as usize) > result.changed.len() {
        human.push(format!(
            "  ... {} more (raise --limit)",
            counts.changed as usize - result.changed.len()
        ));
    }
    human.push(format!(
        "Already triaged: {} shortlisted, {} skipped",
        counts.shortlisted, counts.skipped
    ));
    for (n, what) in [
        (result.excluded_assigned, "assigned issues"),
        (result.excluded_marked, "issues in repositories marked Bans"),
        (counts.repo_skipped, "issues in repositories marked skip"),
        (
            result.excluded_forbidden_label,
            "issues with labels the policy mark forbids for AI",
        ),
        (result.excluded_claimed, "issues claimed by other agents"),
    ] {
        if n > 0 {
            human.push(format!("Excluded {n} {what}"));
        }
    }
    let mut report = Report::new(json!(result))
        .human(human)
        .records("new")
        .also_records("changed");
    for reminder in result.reminders {
        report.meta.remind(reminder);
    }
    for warning in result.warnings {
        report.meta.warn(warning);
        report.meta.partial = true;
    }
    // A null `body_excerpt` on these rows means "never indexed", not "blank".
    for missing in &result.excerpts_not_indexed {
        let (issues, have, them) = if missing.issues == 1 {
            ("1 open issue".to_owned(), "has", "it")
        } else {
            (format!("{} open issues", missing.issues), "have", "them")
        };
        report.meta.warn(format!(
            "{issues} of {repo} {have} no indexed body; `contrib-scout sync --full {repo}` \
             re-lists {them} (about 1 request per 100 open issues and PRs)",
            repo = missing.repo
        ));
    }
    copy_metrics(&mut report, &services);
    Ok(report)
}

fn mark_line(status: &IssueMarkStatus) -> String {
    let mark = &status.mark;
    let mut line = format!("{} {}", mark.issue, mark.verdict);
    if let Some(reason) = &mark.reason {
        line.push_str(&format!(" ({reason})"));
    }
    line.push_str(&format!(
        " — \"{}\" ({} by {})",
        one_line(&mark.note),
        mark.marked_at.format("%Y-%m-%d"),
        mark.marked_by
    ));
    if status.changed_since_mark == Some(true) {
        line.push_str(" [changed since mark]");
    }
    if !status.active {
        line.push_str(" [expired]");
    }
    line
}
