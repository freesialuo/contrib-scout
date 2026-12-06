//! `policy files|show|set|unset|confirm|due|list` (§5, §10). The CLI serves raw
//! text and stores the agent's mark; it never judges the policy itself.

use super::{Context, Services};
use crate::render::Report;
use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use contrib_scout_core::models::{
    note_too_long, Evidence, EvidenceSpec, PolicyFile, PolicyMark, PolicyScope, Requirement,
    ScopeSetting, Stance,
};
use contrib_scout_core::policy::files::{parse_pinned_url, policy_sources, Listing};
use contrib_scout_core::policy::{
    expires_at, reminder_for, repo_reminder, GitHubPolicyFiles, PolicyFetch, PolicyMarks,
    StoreMarks,
};
use contrib_scout_core::store::{CachedPolicyFile, SharedStore, Store, POLICY_SNAPSHOT_PATH};
use contrib_scout_core::{AgentId, Freshness, MarkTarget, RepoName, ScoutError};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::MutexGuard;

#[derive(Subcommand, Debug)]
pub enum PolicyCommand {
    /// Fetch raw candidate policy files: org .github, then the repository. No interpretation.
    Files {
        /// owner/repo
        repo: RepoName,
    },
    /// Show the current mark and its history.
    Show {
        /// owner/repo or org
        target: MarkTarget,
    },
    /// Record the agent's reading of the policy (overwrites; history is kept).
    Set(PolicySetArgs),
    /// Remove a mark (history is kept).
    Unset {
        /// owner/repo or org
        target: MarkTarget,
    },
    /// Re-stamp a mark after re-reading its evidence live: only if every
    /// quoted excerpt is byte-identical (history is kept).
    Confirm(PolicyConfirmArgs),
    /// List marks that are due for review.
    Due,
    /// List every stored mark (repo and org), sorted by target. Zero requests.
    List(PolicyListArgs),
}

#[derive(Args, Debug)]
pub struct PolicyListArgs {
    /// Only marks with this stance (repeatable): bans, restricts, disclose,
    /// allows, welcomes, or none_found.
    #[arg(long = "stance", value_name = "S")]
    pub stances: Vec<Stance>,
    /// Only marks whose review is due (as `policy due`).
    #[arg(long)]
    pub due: bool,
}

#[derive(Args, Debug)]
pub struct PolicySetArgs {
    /// owner/repo or org
    pub target: MarkTarget,
    /// bans, restricts, disclose, allows, welcomes, or none_found.
    #[arg(long, value_name = "S")]
    pub stance: Stance,
    /// Evidence (repeatable, at least one): a path listed by `policy files`
    /// (`owner/.github/PATH` for the org's file), optionally with up to 3
    /// lines to quote (`PATH:10-12`); an absent candidate path that was
    /// checked (for none_found); or a URL.
    #[arg(long = "evidence", value_name = "PATH[:LINES]", required = true)]
    pub evidence: Vec<EvidenceSpec>,
    /// One-line summary shown verbatim in reminders.
    #[arg(long, value_name = "T")]
    pub note: String,
    /// Issue label that must not be worked with AI (repeatable).
    #[arg(long = "forbid-label", value_name = "L")]
    pub forbid_labels: Vec<String>,
    /// PR requirement (repeatable): disclose_in_pr, assisted_by_trailer,
    /// human_written_description, human_written_replies,
    /// maintainer_approval_on_issue, label_pr=LABEL.
    #[arg(long = "require", value_name = "R")]
    pub requirements: Vec<Requirement>,
    /// Scope restriction KEY=VALUE, e.g. pr_text=human_written (repeatable).
    #[arg(long = "scope", value_name = "K=V")]
    pub scope: Vec<ScopeSetting>,
}

#[derive(Args, Debug)]
pub struct PolicyConfirmArgs {
    /// owner/repo or org
    pub target: MarkTarget,
    /// Replace the one-line note (default: keep it).
    #[arg(long, value_name = "T")]
    pub note: Option<String>,
}

pub fn run(ctx: &mut Context<'_>, command: &PolicyCommand) -> Result<Report> {
    match command {
        PolicyCommand::Files { repo } => files(ctx, repo),
        PolicyCommand::Show { target } => show(ctx, target),
        PolicyCommand::Set(args) => set(ctx, args),
        PolicyCommand::Unset { target } => unset(ctx, target),
        PolicyCommand::Confirm(args) => confirm(ctx, args),
        PolicyCommand::Due => due(ctx),
        PolicyCommand::List(args) => list(ctx, args),
    }
}

fn lock(store: &SharedStore) -> MutexGuard<'_, Store> {
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn usage(message: impl Into<String>) -> anyhow::Error {
    ScoutError::Usage(message.into()).into()
}

fn date(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn copy_metrics(report: &mut Report, services: &Services) {
    let metrics = services.gateway.metrics();
    report.meta.requests = metrics.requests;
    report.meta.served_304 = metrics.served_304;
}

fn policy_service(services: &Services) -> GitHubPolicyFiles {
    GitHubPolicyFiles::new(
        services.gateway.clone(),
        services.store.clone(),
        services.config.clone(),
    )
}

// ---------------------------------------------------------------------------
// policy files
// ---------------------------------------------------------------------------

fn files(ctx: &mut Context<'_>, repo: &RepoName) -> Result<Report> {
    let services = ctx.services()?;
    let fetch = policy_service(&services).fetch_report(repo, ctx.freshness())?;
    let reminder = repo_reminder(&lock(&services.store), repo, ctx.now)?;
    let mut report = Report::new(serde_json::to_value(&fetch)?);
    copy_metrics(&mut report, &services);
    for warning in &fetch.warnings {
        report.meta.warn(warning.clone());
        report.meta.partial = true;
    }
    report.meta.remind(reminder);
    report.human = files_human(&fetch);
    Ok(report)
}

fn files_human(fetch: &PolicyFetch) -> Vec<String> {
    let mut lines = Vec::new();
    for source in &fetch.sources {
        lines.push(match &source.commit {
            Some(commit) if source.exists => format!(
                "Source {} at {} (checked {})",
                source.repo,
                short(commit),
                source.checked_at.to_rfc3339()
            ),
            _ => format!("Source {}: not found or empty", source.repo),
        });
    }
    if fetch.files.is_empty() {
        lines.push("No candidate policy files found.".into());
    }
    for file in &fetch.files {
        lines.push(String::new());
        let mut header = format!("=== {}/{} ({} bytes", file.repo, file.path, file.size);
        if file.truncated {
            header.push_str(", truncated");
        }
        header.push_str(&format!(") {}", file.url));
        lines.push(header);
        if let Some(text) = &file.text {
            lines.extend(text.lines().map(str::to_owned));
        }
    }
    if !fetch.absent.is_empty() {
        lines.push(String::new());
        let mut by_repo: Vec<(String, Vec<&str>)> = Vec::new();
        for absent in &fetch.absent {
            let repo = absent.repo.to_string();
            match by_repo.iter_mut().find(|(r, _)| *r == repo) {
                Some((_, paths)) => paths.push(&absent.path),
                None => by_repo.push((repo, vec![&absent.path])),
            }
        }
        for (repo, paths) in by_repo {
            lines.push(format!("Absent in {repo}: {}", paths.join(", ")));
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// policy show
// ---------------------------------------------------------------------------

fn show(ctx: &mut Context<'_>, target: &MarkTarget) -> Result<Report> {
    let store = ctx.open_store()?;
    let mark = store.mark(target)?;
    let history = store.mark_history(target)?;
    let mut data = json!({ "target": target, "mark": mark, "history": history });
    let mut human = Vec::new();
    let mut reminder = None;
    let shown = match target {
        MarkTarget::Repo(repo) => {
            let effective = store.effective_mark(repo)?;
            let repo_reminder = reminder_for(repo, effective.as_ref(), ctx.now);
            data["effective"] = serde_json::to_value(&effective)?;
            data["reminder"] = serde_json::to_value(&repo_reminder)?;
            reminder = Some(repo_reminder);
            if mark.is_none() {
                human.push(match &effective {
                    Some(org) => {
                        format!(
                            "No mark on {target}; the org mark of {} applies.",
                            org.target
                        )
                    }
                    None => format!("No mark on {target}."),
                });
            }
            effective
        }
        MarkTarget::Org(_) => {
            if mark.is_none() {
                human.push(format!("No mark on org {target}."));
            }
            mark.clone()
        }
    };
    if let Some(shown) = &shown {
        human.extend(mark_lines(shown, ctx.now));
    }
    if !history.is_empty() {
        human.push(String::new());
        human.push(format!("History of {target} ({}):", history.len()));
        for event in &history {
            let detail = event
                .mark
                .as_ref()
                .map(|m| format!(" {} — \"{}\"", m.stance, m.note))
                .unwrap_or_default();
            human.push(format!(
                "  {} {} by {}{}",
                event.at.to_rfc3339(),
                event.action,
                event.agent,
                detail
            ));
        }
    }
    let mut report = Report::new(data).human(human);
    if let Some(reminder) = reminder {
        report.meta.remind(reminder);
    }
    Ok(report)
}

fn mark_lines(mark: &PolicyMark, now: DateTime<Utc>) -> Vec<String> {
    let mut lines = vec![
        format!(
            "{} {}: {} — \"{}\"",
            mark.target.kind(),
            mark.target,
            mark.stance.label(),
            mark.note
        ),
        format!(
            "  marked {} by {}; review due {}{}",
            date(mark.marked_at),
            mark.marked_by,
            date(mark.expires_at),
            if mark.review_due(now) { " (now)" } else { "" }
        ),
    ];
    let scope = serde_json::to_value(&mark.scope).unwrap_or(Value::Null);
    if mark.scope != PolicyScope::default() {
        lines.push(format!("  scope: {scope}"));
    }
    if !mark.requirements.is_empty() {
        let names: Vec<String> = mark
            .requirements
            .iter()
            .map(|r| serde_json::to_string(r).unwrap_or_default())
            .collect();
        lines.push(format!("  requirements: {}", names.join(", ")));
    }
    for evidence in &mark.evidence {
        let lines_part = evidence.lines.map(|l| format!(":{l}")).unwrap_or_default();
        lines.push(format!(
            "  evidence {}{} {}",
            evidence.path, lines_part, evidence.url
        ));
        for quoted in evidence.excerpt.lines() {
            lines.push(format!("    > {quoted}"));
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// policy set
// ---------------------------------------------------------------------------

fn set(ctx: &mut Context<'_>, args: &PolicySetArgs) -> Result<Report> {
    let agent = ctx.agent()?;
    // Checked before the evidence is resolved, which may make requests.
    if let Some(message) = note_too_long(&args.note) {
        return Err(usage(message));
    }
    let services = ctx.services()?;
    let mut resolver = EvidenceResolver {
        services: &services,
        target: &args.target,
        freshness: ctx.freshness(),
        fetched: false,
        warnings: Vec::new(),
    };
    let mut evidence = Vec::new();
    for spec in &args.evidence {
        evidence.push(resolver.resolve(spec)?);
    }
    let mut warnings = std::mem::take(&mut resolver.warnings);
    warnings.extend(unpinned_sources(
        &services,
        &resolver.fetch_repo()?,
        &evidence,
    )?);

    let mut scope = PolicyScope::default();
    for setting in &args.scope {
        scope
            .apply(setting)
            .map_err(|error| usage(error.to_string()))?;
    }
    for label in &args.forbid_labels {
        if !scope.forbidden_labels.contains(label) {
            scope.forbidden_labels.push(label.clone());
        }
    }
    let mut requirements: Vec<Requirement> = Vec::new();
    for requirement in &args.requirements {
        if !requirements.contains(requirement) {
            requirements.push(requirement.clone());
        }
    }
    let mark = PolicyMark {
        target: args.target.clone(),
        stance: args.stance.clone(),
        scope,
        requirements,
        evidence,
        note: args.note.trim().to_owned(),
        marked_by: agent,
        marked_at: ctx.now,
        expires_at: expires_at(&services.config, &args.stance, ctx.now),
    };
    let marks = StoreMarks::new(services.store.clone(), services.config.clone(), ctx.now);
    marks.set(&mark)?;

    let mut report = Report::new(json!({ "mark": mark }));
    copy_metrics(&mut report, &services);
    for warning in warnings {
        report.meta.warn(warning);
    }
    let mut human = vec![format!("Recorded mark on {}.", mark.target)];
    human.extend(mark_lines(&mark, ctx.now));
    report.human = human;
    if let MarkTarget::Repo(repo) = &mark.target {
        report
            .meta
            .remind(repo_reminder(&lock(&services.store), repo, ctx.now)?);
    }
    Ok(report)
}

/// `policy set` warnings for policy sources that exist (by their cached
/// snapshot marker; no request) but that no evidence entry is pinned to:
/// `policy confirm` cannot compare them and will refuse the mark.
fn unpinned_sources(
    services: &Services,
    fetch_repo: &RepoName,
    evidence: &[Evidence],
) -> Result<Vec<String>> {
    let pinned: Vec<RepoName> = evidence
        .iter()
        .filter_map(|entry| parse_pinned_url(&entry.url).map(|(repo, _, _)| repo))
        .collect();
    let store = lock(&services.store);
    let mut warnings = Vec::new();
    for source in policy_sources(fetch_repo) {
        if pinned.iter().any(|repo| repo.key() == source.key()) {
            continue;
        }
        let exists = store
            .cached_policy_file(&source, POLICY_SNAPSHOT_PATH)?
            .is_some_and(|marker| marker.data.status == 200);
        if !exists {
            continue;
        }
        let example = if source.key() == fetch_repo.key() {
            "AI_POLICY.md".to_owned()
        } else {
            format!("{source}/AI_POLICY.md")
        };
        warnings.push(format!(
            "no --evidence cites {source}, so `policy confirm` cannot compare its policy files and will refuse this mark; also cite one of its paths, present or absent (e.g. --evidence {example})"
        ));
    }
    Ok(warnings)
}

struct EvidenceResolver<'a> {
    services: &'a Services,
    target: &'a MarkTarget,
    freshness: Freshness,
    /// A policy-files fetch was already attempted for a cache miss.
    fetched: bool,
    warnings: Vec<String>,
}

fn is_url(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

impl EvidenceResolver<'_> {
    /// The repository whose `policy files` covers this target.
    fn fetch_repo(&self) -> Result<RepoName> {
        Ok(match self.target {
            MarkTarget::Repo(repo) => repo.clone(),
            MarkTarget::Org(org) => RepoName::new(org.as_str(), ".github")?,
        })
    }

    /// `(source repository, path)` pairs a non-URL evidence path may refer to.
    fn locations(&self, path: &str) -> Result<Vec<(RepoName, String)>> {
        let owner = self.target.owner();
        let org_repo = RepoName::new(owner, ".github")?;
        let prefix = format!("{owner}/.github/");
        if let Some((head, rest)) = path.split_at_checked(prefix.len()) {
            if !rest.is_empty() && head.eq_ignore_ascii_case(&prefix) {
                return Ok(vec![(org_repo, rest.to_owned())]);
            }
        }
        let path = path.trim_start_matches("./").to_owned();
        Ok(match self.target {
            MarkTarget::Repo(repo) if repo.key() != org_repo.key() => {
                vec![(repo.clone(), path.clone()), (org_repo, path)]
            }
            _ => vec![(org_repo, path)],
        })
    }

    fn lookup(&self, path: &str) -> Result<Option<CachedPolicyFile>> {
        let store = lock(&self.services.store);
        for (repo, path) in self.locations(path)? {
            if let Some(row) = store.cached_policy_file(&repo, &path)? {
                if !row.data.path.is_empty() {
                    return Ok(Some(row.data));
                }
            }
        }
        Ok(None)
    }

    fn resolve(&mut self, spec: &EvidenceSpec) -> Result<Evidence> {
        if is_url(&spec.path) {
            let cached = lock(&self.services.store).cached_policy_file_by_url(&spec.path)?;
            if let Some(row) = cached {
                return self.evidence_from_row(spec, &row.data);
            }
            if spec.lines.is_some() {
                self.warnings.push(format!(
                    "{} is not a cached policy file; recorded its lines without an excerpt",
                    spec.path
                ));
            }
            return Ok(Evidence {
                path: spec.path.clone(),
                lines: spec.lines,
                url: spec.path.clone(),
                excerpt: String::new(),
            });
        }
        let mut row = self.lookup(&spec.path)?;
        if row.is_none() && !self.fetched {
            self.fetched = true;
            let repo = self.fetch_repo()?;
            let service = policy_service(self.services);
            match service.fetch_report(&repo, self.freshness) {
                Ok(fetch) => self.warnings.extend(fetch.warnings),
                Err(error)
                    if matches!(ScoutError::find(&error), Some(ScoutError::NotFound { .. })) => {}
                Err(error) => return Err(error),
            }
            row = self.lookup(&spec.path)?;
        }
        match row {
            Some(row) => self.evidence_from_row(spec, &row),
            None => Err(usage(format!(
                "evidence {} is not among the policy files cached for {}; run `contrib-scout policy files {}` and cite a listed or absent path (owner/.github/PATH for the org's), or a URL",
                spec.path,
                self.target,
                self.fetch_repo()?
            ))),
        }
    }

    fn evidence_from_row(&self, spec: &EvidenceSpec, row: &CachedPolicyFile) -> Result<Evidence> {
        let org_source = match self.target {
            MarkTarget::Repo(repo) => row.repo.key() != repo.key(),
            MarkTarget::Org(_) => false,
        };
        let path = if org_source {
            format!("{}/{}", row.repo, row.path)
        } else {
            row.path.clone()
        };
        let Some(file) = &row.file else {
            // An absent candidate path: records what was checked (none_found).
            if spec.lines.is_some() {
                return Err(usage(format!(
                    "{path} does not exist in {}; it can be cited without lines only",
                    row.repo
                )));
            }
            return Ok(Evidence {
                path,
                lines: None,
                url: row
                    .url
                    .clone()
                    .unwrap_or_else(|| format!("https://github.com/{}", row.repo)),
                excerpt: String::new(),
            });
        };
        let excerpt = match spec.lines {
            None => String::new(),
            Some(range) => {
                let count = (range.end - range.start + 1) as usize;
                if count > Evidence::MAX_EXCERPT_LINES {
                    return Err(usage(format!(
                        "evidence {path}:{range} spans {count} lines; quote at most {}",
                        Evidence::MAX_EXCERPT_LINES
                    )));
                }
                let Some(text) = &file.text else {
                    return Err(usage(format!(
                        "the text of {path} is not cached; run `contrib-scout policy files {}` first",
                        self.fetch_repo()?
                    )));
                };
                let lines: Vec<&str> = text.lines().collect();
                if range.end as usize > lines.len() {
                    let note = if file.truncated {
                        " (cached text is truncated)"
                    } else {
                        ""
                    };
                    return Err(usage(format!(
                        "evidence {path}:{range} is past the end of the file, which has {} lines{note}",
                        lines.len()
                    )));
                }
                lines[range.start as usize - 1..range.end as usize].join("\n")
            }
        };
        Ok(Evidence {
            path,
            lines: spec.lines,
            url: file.url.clone(),
            excerpt,
        })
    }

    /// The source repository and path a stored, non-URL evidence entry was
    /// cited from: the repository, or `owner/.github` for an org path (never
    /// the other, as `policy set`'s fallback would).
    fn cited_source(&self, stored: &Evidence) -> Result<(RepoName, String)> {
        Ok(self
            .locations(&stored.path)?
            .into_iter()
            .next()
            .expect("locations is never empty"))
    }

    /// `policy confirm`'s per-entry guard: re-reads one stored, non-URL
    /// evidence entry from `fetch`, the live snapshot just taken (never from
    /// the shared cache, which another reader may have rewritten since), in
    /// the source it was cited from only. `listings`: that source's listings
    /// at the fetched commit and at the pinned one, for the symbolic-link
    /// check and to tell an unchanged blob.
    fn recheck(
        &self,
        stored: &Evidence,
        fetch: &PolicyFetch,
        listings: Option<(&Listing, &Listing)>,
    ) -> Result<Recheck> {
        let (source, path) = self.cited_source(stored)?;
        let in_source = |repo: &RepoName| repo.key() == source.key();
        let pick = |exact: bool, candidate: &str| {
            if exact {
                candidate == path
            } else {
                candidate.eq_ignore_ascii_case(&path)
            }
        };
        let found = [true, false].into_iter().find_map(|exact| {
            fetch
                .files
                .iter()
                .find(|f| in_source(&f.repo) && pick(exact, &f.path))
                .map(|file| {
                    (
                        file.path.clone(),
                        Some(file.clone()),
                        Some(file.url.clone()),
                    )
                })
                .or_else(|| {
                    fetch
                        .absent
                        .iter()
                        .find(|a| in_source(&a.repo) && pick(exact, &a.path))
                        .map(|absent| (absent.path.clone(), None, absent.url.clone()))
                })
        });
        let Some((found_path, file, url)) = found else {
            return Ok(Recheck::Changed(format!(
                "no longer among the policy files of {source}"
            )));
        };
        let listed_now = listings.and_then(|(head, _)| head.get(&found_path));
        let listed_then = listings.and_then(|(_, then)| then.get(&found_path));
        let symlink = listed_now.is_some_and(|listed| listed.symlink);
        if symlink {
            return Ok(Recheck::Changed(
                "a symbolic link: its text is the link target, not the policy it points to".into(),
            ));
        }
        let row = CachedPolicyFile {
            repo: source.clone(),
            path: found_path,
            status: if file.is_some() { 200 } else { 404 },
            file,
            commit: None,
            url,
            etag: None,
            fetched_at: Utc::now(),
        };
        let spec = EvidenceSpec {
            path: stored.path.clone(),
            lines: stored.lines,
        };
        let current = match self.evidence_from_row(&spec, &row) {
            Ok(current) => current,
            Err(error) if matches!(ScoutError::find(&error), Some(ScoutError::Usage(_))) => {
                let reason = if row.file.is_none() {
                    "the file no longer exists".to_owned()
                } else {
                    format!("{error:#}")
                };
                return Ok(Recheck::Changed(reason));
            }
            Err(error) => return Err(error),
        };
        // Existence and content of unquoted entries are compared with the
        // whole candidate set (`confirm_mark`); only quoted bytes are here.
        let (Some(file), Some(range)) = (&row.file, stored.lines) else {
            return Ok(Recheck::Same(current.url));
        };
        let line_count = file.text.as_deref().map_or(0, |text| text.lines().count());
        // The same blob at both commits is the same bytes, cut or not.
        let same_blob = matches!((listed_now, listed_then), (Some(now), Some(then)) if now == then);
        if file.truncated && range.end as usize >= line_count && !same_blob {
            // The last cached line may be cut short: its tail is not compared.
            return Ok(Recheck::Changed(
                "the quoted lines reach the end of the truncated text; they cannot be compared in full"
                    .into(),
            ));
        }
        Ok(if current.excerpt.as_bytes() == stored.excerpt.as_bytes() {
            Recheck::Same(current.url)
        } else {
            Recheck::Changed("the quoted lines changed".into())
        })
    }
}

/// [`EvidenceResolver::recheck`]'s answer for one evidence entry.
enum Recheck {
    /// Unchanged; its permalink at the current commit.
    Same(String),
    /// Changed or not comparable, with the reason.
    Changed(String),
}

// ---------------------------------------------------------------------------
// policy unset / due
// ---------------------------------------------------------------------------

fn unset(ctx: &mut Context<'_>, target: &MarkTarget) -> Result<Report> {
    let agent = ctx.agent()?;
    let store = ctx.open_store()?.shared();
    if lock(&store).mark(target)?.is_none() {
        return Err(ScoutError::NotFound {
            what: format!("policy mark on {target}"),
        }
        .into());
    }
    let config = ctx.config()?;
    let marks = StoreMarks::new(store.clone(), config, ctx.now);
    let removed = marks.unset(target, &agent)?;
    let mut report =
        Report::new(json!({ "target": target, "removed": removed })).human(vec![format!(
            "Removed the mark on {target} (history kept)."
        )]);
    if let MarkTarget::Repo(repo) = target {
        report
            .meta
            .remind(repo_reminder(&lock(&store), repo, ctx.now)?);
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// policy confirm
// ---------------------------------------------------------------------------

fn confirm(ctx: &mut Context<'_>, args: &PolicyConfirmArgs) -> Result<Report> {
    let agent = ctx.agent()?;
    if ctx.cli.offline {
        return Err(ScoutError::LiveRequired {
            what: "policy confirm".into(),
        }
        .into());
    }
    // Only a replacement note is checked; a stored note is kept as it is.
    if let Some(message) = args.note.as_deref().and_then(note_too_long) {
        return Err(usage(message));
    }
    let services = ctx.services()?;
    let confirmed = confirm_mark(
        &services,
        &args.target,
        args.note.as_deref(),
        agent,
        ctx.now,
    )?;
    let previous = &confirmed.previous;
    let mut report = Report::new(json!({
        "mark": confirmed.mark,
        "previous": {
            "marked_by": previous.marked_by,
            "marked_at": previous.marked_at,
            "expires_at": previous.expires_at,
        },
    }));
    copy_metrics(&mut report, &services);
    for warning in confirmed.warnings {
        report.meta.warn(warning);
    }
    let mut human = vec![format!(
        "Confirmed the mark on {}: its policy files are unchanged.",
        args.target
    )];
    human.extend(mark_lines(&confirmed.mark, ctx.now));
    report.human = human;
    if let MarkTarget::Repo(repo) = &args.target {
        report
            .meta
            .remind(repo_reminder(&lock(&services.store), repo, ctx.now)?);
    }
    Ok(report)
}

/// A re-stamped mark and the stored mark it replaced.
struct Confirmed {
    mark: PolicyMark,
    previous: PolicyMark,
    warnings: Vec<String>,
}

/// Every difference between a source's candidate policy files at the pinned
/// commit (`then`) and now: `{source}/{path}: added|removed|changed`.
fn listing_changes(source: &RepoName, then: &Listing, now: &Listing) -> Vec<String> {
    let paths: BTreeSet<&String> = then.keys().chain(now.keys()).collect();
    paths
        .into_iter()
        .filter_map(|path| {
            let what = match (then.get(path), now.get(path)) {
                (None, Some(_)) => "added",
                (Some(_), None) => "removed",
                (Some(a), Some(b)) if a != b => "changed",
                _ => return None,
            };
            Some(format!("{source}/{path}: {what}"))
        })
        .collect()
}

/// Where a symbolic link at `link` (a repository path) points: `target`
/// resolved against the link's directory. `None` when it leaves the
/// repository (absolute, or above the root).
fn link_target(link: &str, target: &str) -> Option<String> {
    let target = target.trim();
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = link.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// Problems with a source's HEAD listing that the pinned comparison alone
/// does not catch:
/// - the live snapshot and the listing must hold the same candidate files
///   with the same blob ids (both read the same commit);
/// - a candidate that is a symbolic link is compared by its link text only,
///   so it is accepted only when its target is itself a listed candidate
///   (and so compared); otherwise what it points to could change unnoticed.
fn head_problems(source: &RepoName, head: &Listing, fetch: &PolicyFetch) -> Vec<String> {
    let mut problems = Vec::new();
    let fetched: Vec<&PolicyFile> = fetch
        .files
        .iter()
        .filter(|file| file.repo.key() == source.key())
        .collect();
    let agree = fetched.len() == head.len()
        && fetched.iter().all(|file| {
            head.get(&file.path)
                .is_some_and(|listed| file.sha.as_deref() == Some(listed.oid.as_str()))
        });
    if !agree {
        problems.push(format!(
            "{source}: the live policy files and their listing disagree"
        ));
    }
    for path in head
        .iter()
        .filter(|(_, listed)| listed.symlink)
        .map(|(path, _)| path)
    {
        let target = fetched
            .iter()
            .find(|file| &file.path == path)
            .and_then(|file| file.text.as_deref())
            .and_then(|text| link_target(path, text));
        if !target.is_some_and(|target| head.contains_key(&target)) {
            problems.push(format!(
                "{source}/{path}: a symbolic link to a file outside the policy files, which cannot be compared"
            ));
        }
    }
    problems
}

/// `PATH[:LINES]` of a stored evidence entry, as `policy set` took it.
fn evidence_label(evidence: &Evidence) -> String {
    match evidence.lines {
        Some(lines) => format!("{}:{lines}", evidence.path),
        None => evidence.path.clone(),
    }
}

/// `policy confirm`: re-reads the stored mark's policy sources live and,
/// only if nothing in them changed, writes the same judgment with a new
/// stamp and permalinks pinned to the current commit. Unchanged means, with
/// no interpretation of any text:
/// - the whole candidate policy-file set of every source (the repository
///   and `owner/.github`, as `policy files` discovers it) is identical at
///   the commit the evidence is pinned to and at the current HEAD: the same
///   paths with the same git blob ids (byte-identical files) and modes, so
///   a file that was not cited cannot change unnoticed. A source that
///   exists now must be pinned by some evidence entry; a listing that
///   cannot be read is refused;
/// - every cited entry still resolves in the source it was cited from, is
///   not a symbolic link, and its quoted lines equal the stored excerpt;
/// - an external URL cannot be re-read: always refused.
///
/// Anything else is refused with a usage error listing every change; the
/// mark is left as it was.
fn confirm_mark(
    services: &Services,
    target: &MarkTarget,
    note: Option<&str>,
    agent: AgentId,
    now: DateTime<Utc>,
) -> Result<Confirmed> {
    let Some(stored) = lock(&services.store).mark(target)? else {
        return Err(ScoutError::NotFound {
            what: format!("policy mark on {target}"),
        }
        .into());
    };
    let mut resolver = EvidenceResolver {
        services,
        target,
        freshness: Freshness::Live,
        // The live fetch below is the only one.
        fetched: true,
        warnings: Vec::new(),
    };
    let fetch_repo = resolver.fetch_repo()?;
    let refuse = |changes: &[String]| {
        usage(format!(
            "cannot confirm the mark on {target}: the policy changed or cannot be compared ({}); read the policy again with `contrib-scout policy files {fetch_repo}` and record it with `policy set`",
            changes.join("; ")
        ))
    };

    let external: Vec<String> = stored
        .evidence
        .iter()
        .filter(|evidence| is_url(&evidence.path))
        .map(|evidence| {
            format!(
                "{}: an external URL cannot be re-read",
                evidence_label(evidence)
            )
        })
        .collect();
    if !external.is_empty() {
        return Err(refuse(&external));
    }

    // The commit each source was read at, from the evidence permalinks.
    let sources = policy_sources(&fetch_repo);
    let mut changes = Vec::new();
    let mut pinned: Vec<BTreeSet<String>> = vec![BTreeSet::new(); sources.len()];
    for entry in &stored.evidence {
        let Some((repo, commit, _)) = parse_pinned_url(&entry.url) else {
            continue;
        };
        match sources.iter().position(|s| s.key() == repo.key()) {
            Some(i) => {
                pinned[i].insert(commit);
            }
            None => changes.push(format!(
                "{}: pinned to {repo}, which is not a policy source of {target}",
                evidence_label(entry)
            )),
        }
    }
    if !changes.is_empty() {
        return Err(refuse(&changes));
    }

    let service = policy_service(services);
    let fetch = match service.fetch_report(&fetch_repo, Freshness::Live) {
        Ok(fetch) => fetch,
        Err(error) if matches!(ScoutError::find(&error), Some(ScoutError::NotFound { .. })) => {
            return Err(refuse(&[format!("{fetch_repo} was not found on GitHub")]));
        }
        Err(error) => return Err(error),
    };
    resolver.warnings.extend(fetch.warnings.iter().cloned());

    // Every source's candidate set at HEAD and, where HEAD moved, at the
    // pinned commit: one query.
    let mut asked: Vec<(RepoName, String)> = Vec::new();
    // Per source: the indexes of its HEAD and pinned listings in `asked`.
    let mut slots: Vec<Option<(usize, usize)>> = vec![None; sources.len()];
    for (i, source) in sources.iter().enumerate() {
        let head = fetch
            .sources
            .iter()
            .find(|s| s.repo.key() == source.key() && s.exists)
            .and_then(|s| s.commit.clone());
        if pinned[i].len() > 1 {
            changes.push(format!(
                "{source}: the evidence is pinned to several commits"
            ));
            continue;
        }
        match (head, pinned[i].first()) {
            (Some(head), Some(pin)) => {
                asked.push((source.clone(), head.clone()));
                let head_slot = asked.len() - 1;
                let pin_slot = if *pin == head {
                    head_slot
                } else {
                    asked.push((source.clone(), pin.clone()));
                    asked.len() - 1
                };
                slots[i] = Some((head_slot, pin_slot));
            }
            (Some(_), None) => changes.push(format!(
                "{source}: no evidence is pinned to the commit the mark was read at, so its policy files cannot be compared (when setting the mark, cite one of its paths, present or absent)"
            )),
            (None, Some(_)) => changes.push(format!(
                "{source}: no longer readable (deleted, emptied, or private)"
            )),
            // Never cited and absent now: it holds no policy files.
            (None, None) => {}
        }
    }
    let listings = service.listing_at(&asked)?;
    // Per source: its listings at HEAD and at the pinned commit.
    let mut compared: Vec<Option<(&Listing, &Listing)>> = vec![None; sources.len()];
    for (i, source) in sources.iter().enumerate() {
        let Some((head_slot, pin_slot)) = slots[i] else {
            continue;
        };
        for slot in [head_slot, pin_slot] {
            if listings[slot].is_none() {
                changes.push(format!(
                    "{source}: its policy files at {} cannot be listed",
                    short(&asked[slot].1)
                ));
            }
        }
        let (Some(head), Some(then)) = (&listings[head_slot], &listings[pin_slot]) else {
            continue;
        };
        compared[i] = Some((head, then));
        changes.extend(listing_changes(source, then, head));
        changes.extend(head_problems(source, head, &fetch));
    }
    changes.dedup();

    let mut evidence = Vec::new();
    for entry in &stored.evidence {
        let (source, _) = resolver.cited_source(entry)?;
        let listings = sources
            .iter()
            .position(|s| s.key() == source.key())
            .and_then(|i| compared[i]);
        match resolver.recheck(entry, &fetch, listings)? {
            Recheck::Same(url) => evidence.push(Evidence {
                url,
                ..entry.clone()
            }),
            Recheck::Changed(reason) => {
                changes.push(format!("{}: {reason}", evidence_label(entry)));
            }
        }
    }
    if !changes.is_empty() {
        return Err(refuse(&changes));
    }

    let mark = PolicyMark {
        evidence,
        note: note.map_or_else(|| stored.note.clone(), |note| note.trim().to_owned()),
        marked_by: agent,
        marked_at: now,
        expires_at: expires_at(&services.config, &stored.stance, now),
        ..stored.clone()
    };
    let marks = StoreMarks::new(services.store.clone(), services.config.clone(), now);
    if !marks.confirm(&stored, &mark)? {
        anyhow::bail!(
            "the mark on {target} changed while it was being confirmed; check it with `contrib-scout policy show {target}` before confirming again"
        );
    }
    Ok(Confirmed {
        mark,
        previous: stored,
        warnings: resolver.warnings,
    })
}

/// One mark as `policy due` and `policy list` print it: the stored mark plus
/// its `kind` (`repo` / `org`) and `review_due` ([`PolicyMark::review_due`]).
pub(crate) fn mark_entry(mark: &PolicyMark, now: DateTime<Utc>) -> Result<Value> {
    let mut entry = serde_json::to_value(mark)?;
    if let Value::Object(fields) = &mut entry {
        fields.insert("kind".into(), json!(mark.target.kind()));
        fields.insert("review_due".into(), json!(mark.review_due(now)));
    }
    Ok(entry)
}

fn mark_entries(marks: &[PolicyMark], now: DateTime<Utc>) -> Result<Value> {
    marks
        .iter()
        .map(|mark| mark_entry(mark, now))
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
}

fn due(ctx: &mut Context<'_>) -> Result<Report> {
    let store = ctx.open_store()?;
    let marks = store.due_marks(ctx.now)?;
    let mut human = Vec::new();
    if marks.is_empty() {
        human.push("No marks are due for review.".into());
    }
    let mut report = Report::new(mark_entries(&marks, ctx.now)?);
    for mark in &marks {
        match &mark.target {
            // The renderer prints repo reminders prominently; no duplicate line.
            MarkTarget::Repo(repo) => report.meta.remind(reminder_for(repo, Some(mark), ctx.now)),
            MarkTarget::Org(_) => human.push(format!(
                "⚠ org {}: {} — \"{}\" (marked {}) [review due]",
                mark.target,
                mark.stance.label(),
                mark.note,
                date(mark.marked_at)
            )),
        }
    }
    if !marks.is_empty() {
        human.push(format!("{} mark(s) due for review.", marks.len()));
    }
    report.human = human;
    Ok(report)
}

// ---------------------------------------------------------------------------
// policy list
// ---------------------------------------------------------------------------

fn list(ctx: &mut Context<'_>, args: &PolicyListArgs) -> Result<Report> {
    let store = ctx.open_store()?;
    let now = ctx.now;
    let filtered = !args.stances.is_empty() || args.due;
    let marks: Vec<PolicyMark> = store
        .marks()?
        .into_iter()
        .filter(|mark| args.stances.is_empty() || args.stances.contains(&mark.stance))
        .filter(|mark| !args.due || mark.review_due(now))
        .collect();
    let mut human = Vec::new();
    if marks.is_empty() {
        human.push(if filtered {
            "No policy marks match.".into()
        } else {
            "No policy marks stored.".into()
        });
    }
    for mark in &marks {
        human.push(format!(
            "{} {}: {} — \"{}\" (marked {} by {}; review due {}{})",
            mark.target.kind(),
            mark.target,
            mark.stance.label(),
            mark.note,
            date(mark.marked_at),
            mark.marked_by,
            date(mark.expires_at),
            if mark.review_due(now) { " (now)" } else { "" }
        ));
    }
    if !marks.is_empty() {
        human.push(format!("{} mark(s).", marks.len()));
    }
    Ok(Report::new(mark_entries(&marks, now)?).human(human))
}

#[cfg(test)]
mod tests {
    //! `policy confirm` against `FixtureTransport` (the CLI binary builds only
    //! the gh/HTTP transports).
    use super::*;
    use chrono::{TimeDelta, TimeZone};
    use contrib_scout_core::config::Config;
    use contrib_scout_core::gateway::{Budget, Gateway, HostPolicy};
    use contrib_scout_core::models::MarkAction;
    use contrib_scout_core::policy::CANDIDATE_PATHS;
    use contrib_scout_core::transport::fixture::Recorded;
    use contrib_scout_core::transport::{ApiResponse, FixtureTransport};
    use serde_json::Map;
    use std::sync::Arc;

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "2222222222222222222222222222222222222222";
    const NEWER: &str = "3333333333333333333333333333333333333333";
    const ORG_SHA: &str = "9999999999999999999999999999999999999999";
    const ORG_HEAD: &str = "/repos/acme/.github/commits/HEAD";
    const REPO_HEAD: &str = "/repos/acme/widget/commits/HEAD";
    const CONTRIB: &str = "Line one\nNo AI-generated pull requests.\nDisclose AI use.\nLine four\n";
    const README: &str = "# Widget\n";

    /// Root files `(name, text)` of a source at one commit; README.md is
    /// always added. Blob ids follow the text, as git's do.
    type Files<'a> = &'a [(&'a str, &'a str)];

    struct Harness {
        fixture: Arc<FixtureTransport>,
        services: Services,
    }

    fn harness() -> Harness {
        let fixture = Arc::new(FixtureTransport::new());
        let store = Store::memory().unwrap().shared();
        let policy = HostPolicy {
            max_attempts: 1,
            ..HostPolicy::default()
        };
        let gateway = Gateway::new(fixture.clone(), policy, Budget::new(100))
            .with_cache(store.clone())
            .with_sleep(Arc::new(|_| {}));
        Harness {
            fixture,
            services: Services {
                config: Config::default(),
                store,
                gateway: Arc::new(gateway),
            },
        }
    }

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
    }

    fn agent(id: &str) -> AgentId {
        id.parse().unwrap()
    }

    fn target() -> MarkTarget {
        "acme/widget".parse().unwrap()
    }

    fn with_readme<'a>(files: Files<'a>) -> Vec<(&'a str, &'a str)> {
        files
            .iter()
            .copied()
            .chain([("README.md", README)])
            .collect()
    }

    fn oid(name: &str, text: &str) -> String {
        format!("{name}@{text}")
    }

    /// The listed trees of one source (root only); `links` are symlinks.
    fn trees(files: Files<'_>, links: &[&str]) -> Map<String, Value> {
        let entries: Vec<Value> = with_readme(files)
            .iter()
            .map(|(name, text)| {
                let mode = if links.contains(name) {
                    0o120000
                } else {
                    0o100644
                };
                json!({"name": name, "type": "blob", "mode": mode, "oid": oid(name, text),
                       "object": {"byteSize": text.len()}})
            })
            .collect();
        let mut tree = Map::new();
        tree.insert("d0".into(), json!({ "entries": entries }));
        tree.insert("d1".into(), Value::Null);
        tree.insert("d2".into(), Value::Null);
        tree
    }

    /// The fetch of `acme/widget` (and of `acme/.github` when `org` is
    /// given; else it is 404): both HEADs, then one listing with the texts
    /// of the sources whose HEAD moved.
    fn script_sources(
        fixture: &FixtureTransport,
        org: Option<(&str, Files<'_>)>,
        repo: (&str, Files<'_>),
        links: &[&str],
    ) {
        script_moved(
            fixture,
            org.map(|(sha, files)| (sha, Some(files))),
            (repo.0, Some(repo.1)),
            links,
        );
    }

    /// As [`script_sources`]; a source with `None` files kept its HEAD (the
    /// cached snapshot is current), so it is not listed again.
    fn script_moved(
        fixture: &FixtureTransport,
        org: Option<(&str, Option<Files<'_>>)>,
        repo: (&str, Option<Files<'_>>),
        links: &[&str],
    ) {
        match org {
            Some((sha, _)) => fixture.expect_get(
                ORG_HEAD,
                ApiResponse::new(200, sha).with_etag(&format!("\"{sha}\"")),
            ),
            None => fixture.expect_get(
                ORG_HEAD,
                ApiResponse::json(404, &json!({"message": "Not Found"})),
            ),
        };
        fixture.expect_get(
            REPO_HEAD,
            ApiResponse::new(200, repo.0).with_etag(&format!("\"{}\"", repo.0)),
        );
        let mut data = Map::new();
        let sources = org.and_then(|(_, files)| files).into_iter().chain(repo.1);
        for (slot, files) in sources.enumerate() {
            let mut listing = trees(files, links);
            for (j, path) in CANDIDATE_PATHS.iter().enumerate() {
                let blob = with_readme(files)
                    .into_iter()
                    .find(|(name, _)| name == path)
                    .map_or(Value::Null, |(name, text)| {
                        json!({"oid": oid(name, text), "byteSize": text.len(),
                               "isTruncated": false, "text": text})
                    });
                listing.insert(format!("f{j}"), blob);
            }
            data.insert(format!("s{slot}"), Value::Object(listing));
        }
        if !data.is_empty() {
            fixture.expect_graphql(ApiResponse::json(200, &json!({ "data": data })));
        }
    }

    /// The fetch of `acme/widget` at `sha` holding `files` (no org `.github`).
    fn script(fixture: &FixtureTransport, sha: &str, files: Files<'_>) {
        script_sources(fixture, None, (sha, files), &[]);
    }

    /// The answer of `GitHubPolicyFiles::listing_at`, in the order asked:
    /// `None` is a source GitHub cannot read (null, with an error).
    fn expect_listings(fixture: &FixtureTransport, listings: &[Option<(Files<'_>, &[&str])>]) {
        let mut data = Map::new();
        let mut errors = Vec::new();
        for (slot, listing) in listings.iter().enumerate() {
            let value = match listing {
                Some((files, links)) => {
                    let mut tree = trees(files, links);
                    tree.insert("commit".into(), json!({"__typename": "Commit"}));
                    Value::Object(tree)
                }
                None => {
                    errors.push(json!({"type": "NOT_FOUND", "path": [format!("s{slot}")],
                                       "message": "Could not resolve to a Repository"}));
                    Value::Null
                }
            };
            data.insert(format!("s{slot}"), value);
        }
        fixture.expect_graphql(ApiResponse::json(
            200,
            &json!({ "data": data, "errors": errors }),
        ));
    }

    /// A confirm at `sha` holding `now`, the mark pinned to a commit that held `then`.
    fn script_confirm(fixture: &FixtureTransport, sha: &str, now: Files<'_>, then: Files<'_>) {
        script(fixture, sha, now);
        expect_listings(fixture, &[Some((now, &[])), Some((then, &[]))]);
    }

    /// Records a `restricts` mark at `OLD` the way `policy set` does, citing `specs`.
    fn seed(h: &Harness, files: Files<'_>, specs: &[&str]) -> PolicyMark {
        script(&h.fixture, OLD, files);
        seed_mark(h, specs)
    }

    fn seed_mark(h: &Harness, specs: &[&str]) -> PolicyMark {
        let target = target();
        let mut resolver = EvidenceResolver {
            services: &h.services,
            target: &target,
            freshness: Freshness::Default,
            fetched: false,
            warnings: Vec::new(),
        };
        let evidence = specs
            .iter()
            .map(|spec| resolver.resolve(&spec.parse().unwrap()).unwrap())
            .collect();
        h.fixture.assert_drained();
        let mut scope = PolicyScope::default();
        scope
            .apply(&"pr_text=human_written".parse().unwrap())
            .unwrap();
        scope.forbidden_labels.push("good first issue".into());
        let stance = Stance::Restricts;
        let mark = PolicyMark {
            target,
            stance: stance.clone(),
            scope,
            requirements: vec![
                Requirement::DiscloseInPr,
                "label_pr=ai-assisted".parse().unwrap(),
            ],
            evidence,
            note: "AI ok if disclosed; PR text human-written".into(),
            marked_by: agent("a1"),
            marked_at: at(1),
            expires_at: expires_at(&h.services.config, &stance, at(1)),
        };
        StoreMarks::new(h.services.store.clone(), h.services.config.clone(), at(1))
            .set(&mark)
            .unwrap();
        // As stored (second precision), which is what confirm compares.
        lock(&h.services.store).mark(&mark.target).unwrap().unwrap()
    }

    fn confirm(h: &Harness, note: Option<&str>) -> Result<Confirmed> {
        confirm_mark(&h.services, &target(), note, agent("a2"), at(20))
    }

    fn stored(h: &Harness) -> Option<PolicyMark> {
        lock(&h.services.store).mark(&target()).unwrap()
    }

    fn history(h: &Harness) -> Vec<MarkAction> {
        lock(&h.services.store)
            .mark_history(&target())
            .unwrap()
            .into_iter()
            .map(|event| event.action)
            .collect()
    }

    /// The refusal message; asserts it is a usage error (exit 2).
    fn refusal(result: Result<Confirmed>) -> String {
        let error = result.err().expect("confirm must refuse");
        assert!(
            matches!(ScoutError::find(&error), Some(ScoutError::Usage(_))),
            "{error:#}"
        );
        format!("{error:#}")
    }

    #[test]
    fn an_unchanged_policy_at_a_new_commit_is_restamped_and_kept() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        let seeded = seed(&h, files, &["CONTRIBUTING.md:2-3", "AI_POLICY.md"]);
        assert_eq!(
            seeded.evidence[0].excerpt,
            "No AI-generated pull requests.\nDisclose AI use."
        );
        assert!(seeded.evidence[0].url.contains(OLD));

        // HEAD moved (other files changed); no candidate policy file did.
        script_confirm(&h.fixture, NEW, files, files);
        let confirmed = confirm(&h, None).unwrap();
        h.fixture.assert_drained();
        // 3 to seed; 3 for the live fetch and 1 listing query.
        assert_eq!(h.services.gateway.metrics().requests, 7);
        let requests = h.fixture.requests();
        let Some(Recorded::Graphql { variables, .. }) = requests.last() else {
            panic!("expected the listing query last")
        };
        assert_eq!(variables["c0"], json!(NEW));
        assert_eq!(variables["c1"], json!(OLD));
        assert_eq!(variables["d1_0"], json!(format!("{OLD}:")));

        let mark = &confirmed.mark;
        assert_eq!(confirmed.previous, seeded);
        assert_eq!(mark.stance, seeded.stance);
        assert_eq!(mark.scope, seeded.scope);
        assert_eq!(mark.requirements, seeded.requirements);
        assert_eq!(mark.note, seeded.note);
        assert_eq!(mark.marked_by, agent("a2"));
        assert_eq!(mark.marked_at, at(20));
        assert_eq!(mark.expires_at, at(20) + TimeDelta::days(30));
        assert_eq!(mark.evidence.len(), 2);
        for (new, old) in mark.evidence.iter().zip(&seeded.evidence) {
            assert_eq!(
                (&new.path, new.lines, &new.excerpt),
                (&old.path, old.lines, &old.excerpt)
            );
            // Permalinks are pinned to the commit just read.
            assert_eq!(new.url, old.url.replace(OLD, NEW));
        }
        assert_eq!(stored(&h).as_ref(), Some(mark));
        assert_eq!(history(&h), [MarkAction::Set, MarkAction::Confirm]);
        assert!(!mark.review_due(at(20)));

        // At the same commit: the cached snapshot is current, and only HEAD
        // is listed for the comparison.
        script_moved(&h.fixture, None, (NEW, None), &[]);
        expect_listings(&h.fixture, &[Some((files, &[]))]);
        confirm(&h, None).unwrap();
        h.fixture.assert_drained();
    }

    #[test]
    fn the_note_can_be_replaced() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        script_confirm(&h.fixture, NEW, files, files);
        let confirmed = confirm(&h, Some("  Still: disclose AI use  ")).unwrap();
        assert_eq!(confirmed.mark.note, "Still: disclose AI use");
        assert_eq!(stored(&h).unwrap().note, "Still: disclose AI use");
    }

    #[test]
    fn an_empty_note_is_refused_before_writing() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        script_confirm(&h.fixture, NEW, files, files);
        refusal(confirm(&h, Some("   ")));
        assert_eq!(history(&h), [MarkAction::Set]);
    }

    #[test]
    fn a_changed_excerpt_is_refused_and_the_mark_kept() {
        let h = harness();
        let seeded = seed(
            &h,
            &[("CONTRIBUTING.md", CONTRIB)],
            &["CONTRIBUTING.md:2-3", "AI_POLICY.md"],
        );
        // One byte differs in the quoted lines.
        let edited = CONTRIB.replace("Disclose AI use.", "Disclose AI use!");
        script_confirm(
            &h.fixture,
            NEW,
            &[("CONTRIBUTING.md", &edited)],
            &[("CONTRIBUTING.md", CONTRIB)],
        );
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: changed"),
            "{message}"
        );
        assert!(
            message.contains("CONTRIBUTING.md:2-3: the quoted lines changed"),
            "{message}"
        );
        assert!(!message.contains("AI_POLICY.md"), "{message}");
        assert!(
            message.contains("contrib-scout policy files acme/widget"),
            "{message}"
        );
        assert_eq!(stored(&h), Some(seeded));
        assert_eq!(history(&h), [MarkAction::Set]);
    }

    #[test]
    fn a_change_outside_the_quoted_lines_is_refused() {
        let h = harness();
        let seeded = seed(
            &h,
            &[("CONTRIBUTING.md", CONTRIB)],
            &["CONTRIBUTING.md:2-3"],
        );
        let moved = CONTRIB.replace("Line four", "Update: all AI assistance is now banned.");
        script_confirm(
            &h.fixture,
            NEW,
            &[("CONTRIBUTING.md", &moved)],
            &[("CONTRIBUTING.md", CONTRIB)],
        );
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: changed"),
            "{message}"
        );
        // The quoted lines themselves are intact.
        assert!(!message.contains("CONTRIBUTING.md:2-3"), "{message}");
        assert_eq!(stored(&h), Some(seeded));
    }

    #[test]
    fn none_found_is_refused_when_any_candidate_file_changes() {
        // An uncited file gains a ban.
        let h = harness();
        let then: Files<'_> = &[("CONTRIBUTING.md", "Be nice.\n")];
        seed(&h, then, &["AI_POLICY.md"]);
        let banned: Files<'_> = &[(
            "CONTRIBUTING.md",
            "Be nice.\nAI-generated PRs are banned.\n",
        )];
        script_confirm(&h.fixture, NEW, banned, then);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: changed"),
            "{message}"
        );

        // A new policy file appears.
        let h = harness();
        seed(&h, then, &["AI_POLICY.md"]);
        let added: Files<'_> = &[
            ("CONTRIBUTING.md", "Be nice.\n"),
            ("LLM_POLICY.md", "No LLM contributions.\n"),
        ];
        script_confirm(&h.fixture, NEW, added, then);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/LLM_POLICY.md: added"),
            "{message}"
        );

        // The cited, absent path appears.
        let h = harness();
        seed(&h, then, &["AI_POLICY.md"]);
        let cited: Files<'_> = &[
            ("CONTRIBUTING.md", "Be nice.\n"),
            ("AI_POLICY.md", "No AI.\n"),
        ];
        script_confirm(&h.fixture, NEW, cited, then);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/AI_POLICY.md: added"),
            "{message}"
        );

        // Nothing changed: confirmed.
        let h = harness();
        seed(&h, then, &["AI_POLICY.md", "CONTRIBUTING.md"]);
        script_confirm(&h.fixture, NEW, then, then);
        let confirmed = confirm(&h, None).unwrap();
        assert!(confirmed.mark.evidence.iter().all(|e| e.url.contains(NEW)));
    }

    #[test]
    fn a_whole_file_citation_follows_the_file_set() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, files, &["CONTRIBUTING.md"]);
        // Same bytes at a new commit: confirmed.
        script_confirm(&h.fixture, NEW, files, files);
        confirm(&h, None).unwrap();
        // Deleted later: refused.
        script_confirm(&h.fixture, NEWER, &[], files);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: removed"),
            "{message}"
        );
        h.fixture.assert_drained();
    }

    #[test]
    fn quoted_lines_past_the_new_end_are_refused() {
        let h = harness();
        let seeded = seed(&h, &[("CONTRIBUTING.md", CONTRIB)], &["CONTRIBUTING.md:4"]);
        script_confirm(
            &h.fixture,
            NEW,
            &[("CONTRIBUTING.md", "Line one\n")],
            &[("CONTRIBUTING.md", CONTRIB)],
        );
        let message = refusal(confirm(&h, None));
        assert!(message.contains("past the end of the file"), "{message}");
        assert_eq!(stored(&h), Some(seeded));
    }

    #[test]
    fn a_missing_file_is_refused() {
        let h = harness();
        let seeded = seed(&h, &[("CONTRIBUTING.md", CONTRIB)], &["CONTRIBUTING.md:2"]);
        script_confirm(&h.fixture, NEW, &[], &[("CONTRIBUTING.md", CONTRIB)]);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("CONTRIBUTING.md:2: the file no longer exists"),
            "{message}"
        );
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: removed"),
            "{message}"
        );
        assert_eq!(stored(&h), Some(seeded));
        assert_eq!(history(&h), [MarkAction::Set]);
    }

    #[test]
    fn an_unreadable_pinned_listing_is_refused() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        script(&h.fixture, NEW, files);
        expect_listings(&h.fixture, &[Some((files, &[])), None]);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains(&format!(
                "acme/widget: its policy files at {} cannot be listed",
                short(OLD)
            )),
            "{message}"
        );
        h.fixture.assert_drained();
        assert_eq!(history(&h), [MarkAction::Set]);
    }

    #[test]
    fn an_existing_source_must_be_pinned_by_the_evidence() {
        // The org's .github exists but no evidence pins it: not comparable.
        let h = harness();
        let org: Files<'_> = &[("CONTRIBUTING.md", "Org rules.\n")];
        let repo: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        script_sources(&h.fixture, Some((ORG_SHA, org)), (OLD, repo), &[]);
        let mark = seed_mark(&h, &["CONTRIBUTING.md:2"]);
        // `policy set` warns about it from the cached snapshot, without a request.
        let requests = h.fixture.request_count();
        let widget: RepoName = "acme/widget".parse().unwrap();
        let warnings = unpinned_sources(&h.services, &widget, &mark.evidence).unwrap();
        assert_eq!(h.fixture.request_count(), requests);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("no --evidence cites acme/.github")
                && warnings[0].contains("--evidence acme/.github/AI_POLICY.md"),
            "{warnings:?}"
        );
        // The org kept its HEAD (not listed again); the repository moved.
        script_moved(&h.fixture, Some((ORG_SHA, None)), (NEW, Some(repo)), &[]);
        expect_listings(&h.fixture, &[Some((repo, &[])), Some((repo, &[]))]);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/.github: no evidence is pinned"),
            "{message}"
        );
        h.fixture.assert_drained();

        // Citing one of its paths (here an absent one) pins it: confirmed.
        let h = harness();
        script_sources(&h.fixture, Some((ORG_SHA, org)), (OLD, repo), &[]);
        let mark = seed_mark(&h, &["CONTRIBUTING.md:2", "acme/.github/AI_POLICY.md"]);
        assert!(unpinned_sources(&h.services, &widget, &mark.evidence)
            .unwrap()
            .is_empty());
        script_moved(&h.fixture, Some((ORG_SHA, None)), (NEW, Some(repo)), &[]);
        // Org at its pinned commit (listed once), repo at HEAD and pinned.
        expect_listings(
            &h.fixture,
            &[Some((org, &[])), Some((repo, &[])), Some((repo, &[]))],
        );
        let confirmed = confirm(&h, None).unwrap();
        h.fixture.assert_drained();
        assert!(confirmed.mark.evidence[1].url.contains(ORG_SHA));
    }

    #[test]
    fn evidence_is_reread_only_in_the_source_it_was_cited_from() {
        let h = harness();
        let seeded = seed(&h, &[], &["AI_POLICY.md"]);
        // No org .github (404): nothing to warn about.
        let widget: RepoName = "acme/widget".parse().unwrap();
        assert!(unpinned_sources(&h.services, &widget, &seeded.evidence)
            .unwrap()
            .is_empty());
        // The repository is gone; its org's .github exists, without AI_POLICY.md.
        h.fixture
            .expect_get(ORG_HEAD, ApiResponse::new(200, NEWER).with_etag("\"org\""));
        h.fixture.expect_get(
            REPO_HEAD,
            ApiResponse::json(404, &json!({"message": "Not Found"})),
        );
        let mut org = trees(&[], &[]);
        for (j, path) in CANDIDATE_PATHS.iter().enumerate() {
            let blob = if *path == "README.md" {
                json!({"oid": oid("README.md", README), "byteSize": 9,
                       "isTruncated": false, "text": README})
            } else {
                Value::Null
            };
            org.insert(format!("f{j}"), blob);
        }
        h.fixture
            .expect_graphql(ApiResponse::json(200, &json!({"data": {"s0": org}})));
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget: no longer readable"),
            "{message}"
        );
        assert!(
            message.contains("acme/.github: no evidence is pinned"),
            "{message}"
        );
        h.fixture.assert_drained();
        assert_eq!(stored(&h), Some(seeded));
    }

    #[test]
    fn a_cited_symbolic_link_is_refused() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", "docs/real-contributing.md")];
        script_sources(&h.fixture, None, (OLD, files), &["CONTRIBUTING.md"]);
        seed_mark(&h, &["CONTRIBUTING.md:1"]);
        // The link is unchanged; what it points to may not be.
        script_sources(&h.fixture, None, (NEW, files), &["CONTRIBUTING.md"]);
        expect_listings(
            &h.fixture,
            &[
                Some((files, &["CONTRIBUTING.md"])),
                Some((files, &["CONTRIBUTING.md"])),
            ],
        );
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("CONTRIBUTING.md:1: a symbolic link"),
            "{message}"
        );
        h.fixture.assert_drained();
    }

    #[test]
    fn recheck_reads_the_live_fetch_not_the_shared_cache() {
        let h = harness();
        let then: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, then, &["CONTRIBUTING.md:2-3"]);
        let repo: RepoName = "acme/widget".parse().unwrap();
        let old_rows: Vec<CachedPolicyFile> = lock(&h.services.store)
            .cached_policy_files(&repo)
            .unwrap()
            .into_iter()
            .map(|row| row.data)
            .collect();
        let changed = CONTRIB.replace("No AI-generated pull requests.", "AI welcome.");
        script(&h.fixture, NEW, &[("CONTRIBUTING.md", &changed)]);
        let fetch = policy_service(&h.services)
            .fetch_report(&repo, Freshness::Live)
            .unwrap();
        // A concurrent reader that probed before the push writes its old
        // snapshot after the live fetch.
        lock(&h.services.store)
            .replace_policy_files(&repo, &old_rows)
            .unwrap();
        let target = target();
        let resolver = EvidenceResolver {
            services: &h.services,
            target: &target,
            freshness: Freshness::Live,
            fetched: true,
            warnings: Vec::new(),
        };
        let entry = &stored(&h).unwrap().evidence[0];
        assert!(matches!(
            resolver.recheck(entry, &fetch, None).unwrap(),
            Recheck::Changed(reason) if reason == "the quoted lines changed"
        ));
    }

    #[test]
    fn quoted_lines_at_the_end_of_truncated_text_need_the_same_blob() {
        let mut h = harness();
        // The cut falls inside line 3.
        let cut = CONTRIB.find("AI use.").unwrap();
        h.services.config.policy_text_max_bytes = u32::try_from(cut).unwrap();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        let seeded = seed(&h, files, &["CONTRIBUTING.md:2-3"]);
        assert_eq!(
            seeded.evidence[0].excerpt,
            "No AI-generated pull requests.\nDisclose "
        );
        // Only the tail past the cut changed: the cut line compares equal,
        // so the blob decides.
        let edited = CONTRIB.replace("Disclose AI use.", "Disclose nothing.");
        script_confirm(&h.fixture, NEW, &[("CONTRIBUTING.md", &edited)], files);
        let message = refusal(confirm(&h, None));
        assert!(message.contains("truncated text"), "{message}");
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: changed"),
            "{message}"
        );
        assert_eq!(stored(&h), Some(seeded));
        // The same blob at a new commit is the same bytes: confirmed.
        script_confirm(&h.fixture, NEWER, files, files);
        confirm(&h, None).unwrap();
        h.fixture.assert_drained();
    }

    #[test]
    fn an_uncited_symbolic_link_leaving_the_policy_files_is_refused() {
        // R2-ADV5b: CONTRIBUTING.md links outside the candidate set; only an
        // absent path is cited. The link blob is unchanged; its target may not be.
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", "docs/dev/real-contributing.md")];
        script_sources(&h.fixture, None, (OLD, files), &["CONTRIBUTING.md"]);
        seed_mark(&h, &["AI_POLICY.md"]);
        script_sources(&h.fixture, None, (NEW, files), &["CONTRIBUTING.md"]);
        let link: &[&str] = &["CONTRIBUTING.md"];
        expect_listings(&h.fixture, &[Some((files, link)), Some((files, link))]);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget/CONTRIBUTING.md: a symbolic link to a file outside"),
            "{message}"
        );
        h.fixture.assert_drained();

        // A link to another listed candidate is compared through that file.
        let h = harness();
        let files: Files<'_> = &[
            ("CLAUDE.md", "./AGENTS.md"),
            ("AGENTS.md", "Agents: disclose AI use.\n"),
        ];
        script_sources(&h.fixture, None, (OLD, files), &["CLAUDE.md"]);
        seed_mark(&h, &["AGENTS.md:1"]);
        script_sources(&h.fixture, None, (NEW, files), &["CLAUDE.md"]);
        let link: &[&str] = &["CLAUDE.md"];
        expect_listings(&h.fixture, &[Some((files, link)), Some((files, link))]);
        confirm(&h, None).unwrap();
        h.fixture.assert_drained();
    }

    #[test]
    fn partial_listings_are_refused() {
        // R2-ADV9: listings whose blobs carry no ids.
        let h = harness();
        let then: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, then, &["CONTRIBUTING.md:2-3"]);
        script(&h.fixture, NEW, then);
        let entry = |name: &str| json!({"name": name, "type": "blob", "mode": 0o100644});
        let tree = json!({"d0": {"entries": [entry("CONTRIBUTING.md"), entry("README.md")]},
                          "d1": null, "d2": null, "commit": {"__typename": "Commit"}});
        h.fixture.expect_graphql(ApiResponse::json(
            200,
            &json!({"data": {"s0": tree.clone(), "s1": tree}}),
        ));
        let message = refusal(confirm(&h, None));
        assert!(message.contains("cannot be listed"), "{message}");
        h.fixture.assert_drained();

        // R2-ADV10: null root trees without an error.
        let h = harness();
        seed(&h, then, &["CONTRIBUTING.md:2-3"]);
        script(&h.fixture, NEW, then);
        let empty = json!({"d0": null, "d1": null, "d2": null, "commit": {"__typename": "Commit"}});
        h.fixture.expect_graphql(ApiResponse::json(
            200,
            &json!({"data": {"s0": empty.clone(), "s1": empty}}),
        ));
        let message = refusal(confirm(&h, None));
        assert!(message.contains("cannot be listed"), "{message}");
        h.fixture.assert_drained();
        assert_eq!(history(&h), [MarkAction::Set]);
    }

    #[test]
    fn a_live_snapshot_that_disagrees_with_the_listing_is_refused() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        script(&h.fixture, NEW, files);
        // The listing at HEAD also shows a file the snapshot did not.
        let more: Files<'_> = &[("CONTRIBUTING.md", CONTRIB), ("AGENTS.md", "x\n")];
        expect_listings(&h.fixture, &[Some((more, &[])), Some((more, &[]))]);
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("acme/widget: the live policy files and their listing disagree"),
            "{message}"
        );
    }

    #[test]
    fn link_targets_resolve_against_the_link_directory() {
        assert_eq!(
            link_target("CLAUDE.md", "AGENTS.md").as_deref(),
            Some("AGENTS.md")
        );
        assert_eq!(
            link_target(".github/CONTRIBUTING.md", "../docs/CONTRIBUTING.md\n").as_deref(),
            Some("docs/CONTRIBUTING.md")
        );
        assert_eq!(link_target("CONTRIBUTING.md", "../outside.md"), None);
        assert_eq!(link_target("CONTRIBUTING.md", "/etc/passwd"), None);
    }

    #[test]
    fn no_mark_is_not_found_without_requests() {
        let h = harness();
        let error = confirm(&h, None).err().unwrap();
        assert!(
            matches!(ScoutError::find(&error), Some(ScoutError::NotFound { .. })),
            "{error:#}"
        );
        assert_eq!(h.fixture.request_count(), 0);
    }

    #[test]
    fn external_url_evidence_is_refused_without_requests() {
        let h = harness();
        let mark = PolicyMark {
            target: target(),
            stance: Stance::Allows,
            scope: PolicyScope::default(),
            requirements: Vec::new(),
            evidence: vec![Evidence {
                path: "https://widget.example/ai".into(),
                lines: None,
                url: "https://widget.example/ai".into(),
                excerpt: String::new(),
            }],
            note: "AI welcome per website".into(),
            marked_by: agent("a1"),
            marked_at: at(1),
            expires_at: at(15),
        };
        lock(&h.services.store).put_mark(&mark).unwrap();
        let message = refusal(confirm(&h, None));
        assert!(
            message.contains("https://widget.example/ai: an external URL cannot be re-read"),
            "{message}"
        );
        assert_eq!(h.fixture.request_count(), 0);
        assert_eq!(stored(&h), Some(mark));
    }
}
