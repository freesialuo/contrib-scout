//! `track add|rm|list`: the scope refreshed by scheduled sync (§9, §10). Step 5 owns this file.

use super::Context;
use crate::render::Report;
use anyhow::Result;
use clap::Subcommand;
use contrib_scout_core::policy::reminder_for;
use contrib_scout_core::store::tracked::TrackedStatus;
use contrib_scout_core::store::Store;
use contrib_scout_core::RepoName;
use serde_json::json;

#[derive(Subcommand, Debug)]
pub enum TrackCommand {
    /// Track a repository.
    Add {
        /// owner/repo
        repo: RepoName,
    },
    /// Stop tracking a repository.
    Rm {
        /// owner/repo
        repo: RepoName,
    },
    /// List tracked repositories with their sync health (local only).
    ///
    /// Each entry adds `last_sync_at`, `partial`, and `open_issues` from the
    /// local sync state and index (null when never synced), and `stale`: a
    /// scheduled sync would refresh it (never synced, partial, or older than
    /// `issue_index_ttl`).
    List,
}

/// `owner/repo  (added DATE by AGENT)  synced DATE, N open issues [stale]`.
fn list_line(entry: &TrackedStatus) -> String {
    let tracked = &entry.tracked;
    let mut line = format!(
        "{}  (added {}{})",
        tracked.repo,
        tracked.added_at.format("%Y-%m-%d"),
        tracked
            .added_by
            .as_ref()
            .map(|by| format!(" by {by}"))
            .unwrap_or_default()
    );
    if entry.never_synced() {
        line.push_str("  never synced");
    } else {
        match entry.last_sync_at {
            Some(at) => line.push_str(&format!("  synced {}", at.format("%Y-%m-%d %H:%M UTC"))),
            None => line.push_str("  sync started"),
        }
        if let Some(open) = entry.open_issues {
            line.push_str(&format!(
                ", {open} open issue{}",
                if open == 1 { "" } else { "s" }
            ));
        }
        if entry.partial == Some(true) {
            line.push_str(" [partial]");
        }
    }
    if entry.stale {
        line.push_str(" [stale]");
    }
    line
}

fn remind(report: &mut Report, store: &Store, repo: &RepoName, ctx: &Context<'_>) -> Result<()> {
    let mark = store.effective_mark(repo)?;
    report
        .meta
        .remind(reminder_for(repo, mark.as_ref(), ctx.now));
    Ok(())
}

pub fn run(ctx: &mut Context<'_>, command: &TrackCommand) -> Result<Report> {
    let mut store = ctx.open_store()?;
    match command {
        TrackCommand::Add { repo } => {
            let agent = ctx.cli.agent.clone();
            let added = store.add_tracked(repo, agent.as_ref(), ctx.now)?;
            let mut report = Report::new(json!({ "repo": repo, "added": added }));
            remind(&mut report, &store, repo, ctx)?;
            report.human = vec![if added {
                format!("Tracking {repo}")
            } else {
                format!("{repo} is already tracked")
            }];
            Ok(report)
        }
        TrackCommand::Rm { repo } => {
            let removed = store.remove_tracked(repo)?;
            let mut report = Report::new(json!({ "repo": repo, "removed": removed }));
            remind(&mut report, &store, repo, ctx)?;
            report.human = vec![if removed {
                format!("Stopped tracking {repo}")
            } else {
                format!("{repo} was not tracked")
            }];
            Ok(report)
        }
        TrackCommand::List => {
            let ttl = ctx.config()?.ttls().issue_index;
            let tracked = store.tracked_status(ctx.now, ttl)?;
            let mut report = Report::new(serde_json::to_value(&tracked)?);
            for entry in &tracked {
                remind(&mut report, &store, &entry.tracked.repo, ctx)?;
            }
            report.human = if tracked.is_empty() {
                vec!["No tracked repositories.".into()]
            } else {
                tracked.iter().map(list_line).collect()
            };
            Ok(report)
        }
    }
}
