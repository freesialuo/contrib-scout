//! `policy files|show|set|unset|confirm|due|list` (§5, §10). The CLI serves raw
//! text and stores the agent's mark; it never judges the policy itself.

use super::{Context, Services};
use crate::render::{one_line, Report};
use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use contrib_scout_core::models::{
    normalize_label, note_problem, Evidence, EvidenceSpec, LineRange, PolicyFile, PolicyMark,
    PolicyScope, Requirement, Restriction, ScopeSetting, Stance,
};
use contrib_scout_core::policy::files::{
    is_candidate_path, parse_pinned_url, pinned_url, policy_sources, FileAt, FoundFile, Listing,
};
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
    /// or any other file of the repository (`owner/.github/PATH` for the
    /// org's), optionally with up to 3 lines to quote (`PATH:10-12`); an
    /// absent candidate path that was checked (for none_found); or a URL,
    /// which `policy confirm` cannot re-read.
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
    let mut report = match command {
        PolicyCommand::Files { repo } => files(ctx, repo),
        PolicyCommand::Show { target } => show(ctx, target),
        PolicyCommand::Set(args) => set(ctx, args),
        PolicyCommand::Unset { target } => unset(ctx, target),
        PolicyCommand::Confirm(args) => confirm(ctx, args),
        PolicyCommand::Due => due(ctx),
        PolicyCommand::List(args) => list(ctx, args),
    }?;
    // Every human line is one line: multi-line text (a policy file, an
    // excerpt) is already split into lines, so this folds only line breaks
    // inside stored notes.
    report.human = report.human.iter().map(|line| one_line(line)).collect();
    Ok(report)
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
    if let Some(message) = note_problem(&args.note) {
        return Err(usage(message));
    }
    let services = ctx.services()?;
    let mut resolver = EvidenceResolver {
        services: &services,
        target: &args.target,
        freshness: ctx.freshness(),
        fetched: false,
        warnings: Vec::new(),
        other_files: Vec::new(),
    };
    let evidence = resolver.resolve_all(&args.evidence)?;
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
    warnings.extend(mark_warnings(&lock(&services.store), &mark));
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

/// `policy set` warnings about the mark itself, from local data only (no
/// request): facts for the agent to check, never a block.
/// - a repository mark overrides its org's mark, so the org's forbidden
///   labels, requirements and restrictive scope it does not repeat no longer
///   apply to the repository;
/// - a forbidden label that matches no label of the indexed issues (of the
///   repository, or of every repository of the org for an org mark), with
///   the indexed labels that differ from it only in emoji, symbols or case;
/// - a stance that contradicts the mark's own scope or rules.
///
/// A check that cannot read what it needs (a stored row this version cannot
/// decode, say) becomes one warning saying so: warnings never fail a set.
fn mark_warnings(store: &Store, mark: &PolicyMark) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(org) = match &mark.target {
        MarkTarget::Repo(repo) => repo.owner().parse().ok().map(MarkTarget::Org),
        MarkTarget::Org(_) => None,
    } {
        let repo = &mark.target;
        match store.mark(&org) {
            Ok(Some(org_mark)) => {
                let dropped = dropped_org_rules(&org_mark, mark);
                if !dropped.is_empty() {
                    warnings.push(format!(
                        "this repository mark overrides the org mark on {org} ({}), so these of its rules no longer apply to {repo}: {}; if the org policy still covers {repo}, add them with --forbid-label, --require or --scope",
                        org_mark.stance,
                        dropped.join("; ")
                    ));
                }
            }
            Ok(None) => {}
            Err(error) => {
                warnings.push(format!("could not check the org mark on {org}: {error:#}"))
            }
        }
    }
    match unmatched_labels(store, mark) {
        Ok(unmatched) => warnings.extend(unmatched),
        Err(error) => warnings.push(format!(
            "could not check --forbid-label against the indexed issue labels: {error:#}"
        )),
    }
    warnings.extend(contradiction(mark));
    warnings
}

/// The scope restrictions of a mark, by `--scope` key.
fn restrictions(scope: &PolicyScope) -> [(&'static str, &Restriction); 4] {
    [
        ("code", &scope.code),
        ("pr_text", &scope.pr_text),
        ("comments", &scope.comments),
        ("autonomous_agents", &scope.autonomous_agents),
    ]
}

/// How strongly a restriction binds; `None` for a value written by a newer version.
fn strictness(restriction: &Restriction) -> Option<u8> {
    match restriction {
        Restriction::Unspecified | Restriction::Allowed => Some(0),
        Restriction::Disclose => Some(1),
        Restriction::HumanWritten => Some(2),
        Restriction::Forbidden => Some(3),
        Restriction::Unknown(_) => None,
    }
}

/// A requirement as `--require` takes it.
fn requirement_name(requirement: &Requirement) -> String {
    match requirement {
        Requirement::LabelPr(label) => format!("label_pr={label}"),
        other => match serde_json::to_value(other) {
            Ok(Value::String(name)) => name,
            Ok(value) => value.to_string(),
            Err(_) => format!("{other:?}"),
        },
    }
}

/// The rules of the org mark `org` that the repository mark `repo` does not
/// keep: forbidden labels it does not forbid (as gates match labels),
/// requirements it lacks, and scope restrictions it makes looser.
fn dropped_org_rules(org: &PolicyMark, repo: &PolicyMark) -> Vec<String> {
    let mut dropped = Vec::new();
    for label in &org.scope.forbidden_labels {
        if !repo.scope.forbids_label(label) {
            dropped.push(format!("forbidden label `{label}`"));
        }
    }
    for requirement in &org.requirements {
        if !repo.requirements.contains(requirement) {
            dropped.push(format!("requirement {}", requirement_name(requirement)));
        }
    }
    let ours = restrictions(&repo.scope);
    for (key, theirs) in restrictions(&org.scope) {
        let mine = ours.iter().find(|(k, _)| *k == key).map(|(_, r)| *r);
        let looser = match (strictness(theirs), mine.and_then(strictness)) {
            (Some(theirs), Some(mine)) => theirs > 0 && mine < theirs,
            (None, _) => mine != Some(theirs),
            (Some(_), None) => false,
        };
        if looser {
            dropped.push(format!("scope {key}={theirs}"));
        }
    }
    if org.scope.needs_prior_approval && !repo.scope.needs_prior_approval {
        dropped.push("scope needs_prior_approval=true".into());
    }
    dropped
}

/// A label reduced to its letters and digits, lowercase, one space between
/// words: emoji, symbols and case set aside. For suggestions only; gates and
/// candidates match labels with [`normalize_label`].
fn loose_label(label: &str) -> String {
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Forbidden labels that match no label of the indexed issues the mark
/// covers. Nothing indexed: nothing to compare with, so one notice saying
/// the labels went unchecked and how to index the issues.
fn unmatched_labels(store: &Store, mark: &PolicyMark) -> Result<Vec<String>> {
    if mark.scope.forbidden_labels.is_empty() {
        return Ok(Vec::new());
    }
    let ((count, labels), covered) = match &mark.target {
        MarkTarget::Repo(repo) => (
            store.indexed_labels(repo.owner(), Some(repo))?,
            repo.to_string(),
        ),
        MarkTarget::Org(org) => (
            store.indexed_labels(org.as_str(), None)?,
            format!("{org}'s repositories"),
        ),
    };
    if count == 0 {
        let sync = match &mark.target {
            MarkTarget::Repo(repo) => format!("run `contrib-scout sync {repo}`"),
            MarkTarget::Org(org) => {
                format!("run `contrib-scout sync {org}/REPO` for the repositories it covers")
            }
        };
        return Ok(vec![format!(
            "cannot check --forbid-label: no indexed issues of {covered}; {sync} (a later `policy set` checks the labels against them)"
        )]);
    }
    let issues = if count == 1 { "issue" } else { "issues" };
    let mut warnings = Vec::new();
    for forbidden in &mark.scope.forbidden_labels {
        let key = normalize_label(forbidden);
        if labels.iter().any(|label| normalize_label(label) == key) {
            continue;
        }
        let mut warning = format!(
            "--forbid-label `{forbidden}` matches no label of the {count} indexed {issues} of {covered}, so it excludes none of them (labels are matched ignoring only case, `-`/`_` and spacing)"
        );
        let loose = loose_label(forbidden);
        let similar: Vec<String> = labels
            .iter()
            .filter(|label| !loose.is_empty() && loose_label(label) == loose)
            .map(|label| format!("`{label}`"))
            .collect();
        if !similar.is_empty() {
            warning.push_str(&format!(
                "; similar indexed labels, apart from emoji, symbols and case: {}",
                similar.join(", ")
            ));
        }
        warnings.push(warning);
    }
    Ok(warnings)
}

/// A stance the mark's own scope or rules contradict:
/// - `bans` with an `allowed` scope, or with PR requirements (a banned
///   contribution has no PR to meet them);
/// - `welcomes` or `allows` with `code=forbidden`;
/// - `none_found` with forbidden labels, any scope other than the default,
///   or requirements (no policy text was found to take them from).
fn contradiction(mark: &PolicyMark) -> Option<String> {
    let requirements = || {
        mark.requirements
            .iter()
            .map(|r| format!("requirement {}", requirement_name(r)))
    };
    let with: Vec<String> = match mark.stance {
        Stance::Bans => {
            let allowed: Vec<String> = restrictions(&mark.scope)
                .into_iter()
                .filter(|(_, restriction)| **restriction == Restriction::Allowed)
                .map(|(key, _)| format!("{key}=allowed"))
                .collect();
            let scope = (!allowed.is_empty()).then(|| format!("scope {}", allowed.join(", ")));
            scope.into_iter().chain(requirements()).collect()
        }
        Stance::Welcomes | Stance::Allows if mark.scope.code == Restriction::Forbidden => {
            vec!["scope code=forbidden".to_owned()]
        }
        Stance::NoneFound => {
            let scope: Vec<String> = restrictions(&mark.scope)
                .into_iter()
                .filter(|(_, restriction)| **restriction != Restriction::Unspecified)
                .map(|(key, restriction)| format!("{key}={restriction}"))
                .chain(
                    mark.scope
                        .needs_prior_approval
                        .then(|| "needs_prior_approval=true".to_owned()),
                )
                .collect();
            mark.scope
                .forbidden_labels
                .iter()
                .map(|label| format!("forbidden label `{label}`"))
                .chain((!scope.is_empty()).then(|| format!("scope {}", scope.join(", "))))
                .chain(requirements())
                .collect()
        }
        _ => Vec::new(),
    };
    (!with.is_empty()).then(|| {
        format!(
            "stance {} together with {}: the mark contradicts itself; check it against the policy text",
            mark.stance,
            with.join(", ")
        )
    })
}

struct EvidenceResolver<'a> {
    services: &'a Services,
    target: &'a MarkTarget,
    freshness: Freshness,
    /// A policy-files fetch was already attempted for a cache miss.
    fetched: bool,
    warnings: Vec<String>,
    /// Cited files outside the candidate set, read once per file.
    other_files: Vec<CachedPolicyFile>,
}

fn is_url(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// A relative path inside a repository: no leading or trailing `/`, and no
/// empty, `.` or `..` component.
fn is_repo_path(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// A GitHub file URL into one of `target`'s policy sources (the repository,
/// or its owner's `.github`), `https://github.com/{source}/blob/{ref}/{PATH}`
/// with an optional `#Lx` or `#Lx-Ly` fragment, as the `PATH[:LINES]`
/// evidence `policy set` takes for that file (`owner/.github/PATH` for the
/// org's in a repository mark): `(source, ref, citation)`. Lines come from
/// the fragment, else from `lines` (`URL:x-y`). `None` for any other URL,
/// and for a repository file under `owner/.github/` (that citation names the
/// org's file).
/// Mechanical only: the citation is read at the current snapshot, which may
/// differ from `ref`.
fn blob_citation(
    url: &str,
    lines: Option<LineRange>,
    target: &MarkTarget,
) -> Option<(RepoName, String, EvidenceSpec)> {
    let rest = ["https://", "http://"]
        .iter()
        .find_map(|scheme| strip_prefix_ignore_case(url, scheme))?;
    let rest = ["github.com/", "www.github.com/"]
        .iter()
        .find_map(|host| strip_prefix_ignore_case(rest, host))?;
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let rest = rest.split_once('?').map_or(rest, |(path, _)| path);
    let mut parts = rest.splitn(5, '/');
    let (owner, name, blob, reference, path) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    if blob != "blob" || reference.is_empty() || !is_repo_path(path) {
        return None;
    }
    let source = RepoName::new(owner, name).ok()?;
    let fetch_repo = match target {
        MarkTarget::Repo(repo) => repo.clone(),
        MarkTarget::Org(org) => RepoName::new(org.as_str(), ".github").ok()?,
    };
    let source = policy_sources(&fetch_repo)
        .into_iter()
        .find(|s| s.key() == source.key())?;
    let lines = fragment_lines(fragment).or(lines);
    let path = match target {
        MarkTarget::Repo(repo) if repo.key() != source.key() => format!("{source}/{path}"),
        // A file of the repository under `owner/.github/` would read back
        // as the org's file of that name: no citation names it.
        _ if strip_prefix_ignore_case(path, &format!("{}/.github/", target.owner())).is_some() => {
            return None
        }
        _ => path.to_owned(),
    };
    Some((source, reference.to_owned(), EvidenceSpec { path, lines }))
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, rest) = text.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

/// The lines of a GitHub line fragment: `L5`, `L5-L7` (column suffixes such
/// as `L5C2` are ignored); `None` for any other fragment.
fn fragment_lines(fragment: &str) -> Option<LineRange> {
    let line = |part: &str| -> Option<String> {
        let digits = part.strip_prefix('L')?;
        let digits = digits.split_once('C').map_or(digits, |(line, _)| line);
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.to_owned())
    };
    let (start, end) = fragment.split_once('-').unwrap_or((fragment, fragment));
    format!("{}-{}", line(start)?, line(end)?).parse().ok()
}

/// The `policy set` warning for a file URL that could not be cited as the
/// file (`citation`), so it was recorded as a URL.
fn kept_as_url(
    spec: &EvidenceSpec,
    source: &RepoName,
    citation: &EvidenceSpec,
    error: &anyhow::Error,
) -> String {
    format!(
        "--evidence {} is a file of {source}, but it could not be cited as --evidence {} ({error:#}); recorded as a URL, which `policy confirm` cannot re-read",
        spec.path,
        spec_label(citation)
    )
}

/// `PATH[:LINES]` as `--evidence` takes it.
fn spec_label(spec: &EvidenceSpec) -> String {
    match spec.lines {
        Some(lines) => format!("{}:{lines}", spec.path),
        None => spec.path.clone(),
    }
}

/// A file read by path as a policy-files row, pinned to `commit`.
fn found_row(source: &RepoName, commit: &str, path: &str, file: FoundFile) -> CachedPolicyFile {
    let url = pinned_url(source, commit, path);
    let now = Utc::now();
    CachedPolicyFile {
        repo: source.clone(),
        path: path.to_owned(),
        status: 200,
        file: Some(PolicyFile {
            repo: source.clone(),
            path: path.to_owned(),
            url: url.clone(),
            text: Some(file.text),
            truncated: file.truncated,
            size: file.size,
            sha: Some(file.oid),
            fetched_at: now,
        }),
        commit: Some(commit.to_owned()),
        url: Some(url),
        etag: None,
        fetched_at: now,
    }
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

    /// The one policy-files fetch (as `self.freshness` allows) a `policy
    /// set` may take; later cache misses never refresh the snapshot again.
    fn ensure_fetched(&mut self) -> Result<()> {
        if self.fetched {
            return Ok(());
        }
        self.fetched = true;
        let repo = self.fetch_repo()?;
        match policy_service(self.services).fetch_report(&repo, self.freshness) {
            Ok(fetch) => self.warnings.extend(fetch.warnings),
            Err(error) if matches!(ScoutError::find(&error), Some(ScoutError::NotFound { .. })) => {
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Every `--evidence` of one `policy set`, pinned to one commit per
    /// source. When any of them would miss the cache (a candidate not cached,
    /// or any other repository file, which is never cached), the one refresh
    /// is taken before the first is resolved, so no evidence can be quoted
    /// from a snapshot that a later refresh replaces.
    ///
    /// A URL of a file in one of the target's policy sources
    /// ([`blob_citation`]) is cited as the `PATH[:LINES]` it names, which
    /// `policy confirm` can re-read, with a warning. That conversion is best
    /// effort and never takes the refresh itself (a refresh only the
    /// conversion wanted could move the other citations to a newer snapshot
    /// and fail them): without one, it is read from the snapshot already
    /// cached, a file outside the candidates at that snapshot's commit.
    /// When it cannot be read so, the URL is recorded as before, with a
    /// warning saying why.
    fn resolve_all(&mut self, specs: &[EvidenceSpec]) -> Result<Vec<Evidence>> {
        let mut converted = Vec::with_capacity(specs.len());
        for spec in specs {
            converted.push(self.convertible(spec)?);
        }
        let mut plain_miss = false;
        for spec in specs.iter().filter(|spec| !is_url(&spec.path)) {
            if self.misses(spec)? {
                plain_miss = true;
                break;
            }
        }
        if plain_miss {
            self.ensure_fetched()?;
        } else {
            // No refresh in this set: every citation, converted ones
            // included, is read from (or pinned to) the cached snapshot.
            self.fetched = true;
        }
        specs
            .iter()
            .zip(converted)
            .map(|(spec, conversion)| match conversion {
                Some(conversion) => self.resolve_converted(spec, conversion),
                None => self.resolve(spec),
            })
            .collect()
    }

    /// Whether resolving `spec` (not a URL) needs the policy-files refresh:
    /// a candidate not cached, or any other file (never cached).
    fn misses(&self, spec: &EvidenceSpec) -> Result<bool> {
        let (_, path) = self.cited_location(&spec.path)?;
        Ok(!is_candidate_path(&path) || self.lookup(&spec.path)?.is_none())
    }

    /// The [`blob_citation`] of a URL `spec` that is not already a cached
    /// policy file's pinned URL (that one resolves to the file as it is).
    fn convertible(&self, spec: &EvidenceSpec) -> Result<Option<(RepoName, String, EvidenceSpec)>> {
        if !is_url(&spec.path) {
            return Ok(None);
        }
        if lock(&self.services.store)
            .cached_policy_file_by_url(&spec.path)?
            .is_some()
        {
            return Ok(None);
        }
        Ok(blob_citation(&spec.path, spec.lines, self.target))
    }

    /// `spec`, a URL, resolved as `citation` (see [`EvidenceResolver::resolve_all`]).
    fn resolve_converted(
        &mut self,
        spec: &EvidenceSpec,
        (source, reference, citation): (RepoName, String, EvidenceSpec),
    ) -> Result<Evidence> {
        let row = self.lookup(&citation.path)?;
        let resolved = match row {
            Some(row) if row.file.is_none() => Err(usage(format!(
                "{} does not exist in {} as last listed",
                row.path, row.repo
            ))),
            // The citation must read back from `source` itself: a plain
            // path falls back to the org's file of that name when the
            // repository's snapshot has none.
            _ => self.resolve(&citation).and_then(|evidence| {
                match parse_pinned_url(&evidence.url) {
                    Some((repo, _, _)) if repo.key() == source.key() => Ok(evidence),
                    Some((repo, _, _)) => Err(usage(format!(
                        "the snapshot of {source} has no such file, so that citation reads the file of {repo}"
                    ))),
                    None => Err(usage(format!(
                        "it does not read back as a file of {source}"
                    ))),
                }
            }),
        };
        match resolved {
            Ok(evidence) => {
                let at = parse_pinned_url(&evidence.url)
                    .map_or_else(String::new, |(_, commit, _)| {
                        format!(" at {}", short(&commit))
                    });
                self.warnings.push(format!(
                    "--evidence {} is a file of {source}: recorded as --evidence {}, quoted from the current snapshot of {source}{at}, not from `{reference}`; check that the excerpt is the text you meant",
                    spec.path,
                    spec_label(&citation)
                ));
                Ok(evidence)
            }
            Err(error) => {
                self.warnings
                    .push(kept_as_url(spec, &source, &citation, &error));
                self.resolve(spec)
            }
        }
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
        let (source, path) = self.cited_location(&spec.path)?;
        if !is_repo_path(&path) {
            return Err(usage(format!(
                "evidence {} is not a repository path; cite PATH[:LINES] from the repository root ({}/.github/PATH for the org's), or a URL",
                spec.path,
                self.target.owner()
            )));
        }
        let mut row = self.lookup(&spec.path)?;
        // A file outside the candidates is never in the snapshot, so it
        // always takes the one refresh first: it is then read at the commit
        // every later citation of its source is pinned to.
        if row.is_none() && !self.fetched {
            self.ensure_fetched()?;
            row = self.lookup(&spec.path)?;
        }
        match row {
            Some(row) => self.evidence_from_row(spec, &row),
            None if !is_candidate_path(&path) => {
                let row = self.other_file(&source, &path)?;
                self.evidence_from_row(spec, &row)
            }
            None => Err(usage(format!(
                "evidence {} is not among the policy files cached for {}; run `contrib-scout policy files {}` and cite a listed or absent path (owner/.github/PATH for the org's), or a URL",
                spec.path,
                self.target,
                self.fetch_repo()?
            ))),
        }
    }

    /// How evidence names `path` of `source`: as is, or `owner/.github/PATH`
    /// for the org's file in a repository mark.
    fn cited_path(&self, source: &RepoName, path: &str) -> String {
        let org_source = match self.target {
            MarkTarget::Repo(repo) => source.key() != repo.key(),
            MarkTarget::Org(_) => false,
        };
        if org_source {
            format!("{source}/{path}")
        } else {
            path.to_owned()
        }
    }

    /// A cited file outside the candidate set, read by path (one request
    /// per file) at the commit `source`'s policy files were listed at, so
    /// all evidence of a source is pinned to one commit. Never cached in
    /// the policy-files snapshot, which holds the candidates only.
    fn other_file(&mut self, source: &RepoName, path: &str) -> Result<CachedPolicyFile> {
        let read = self
            .other_files
            .iter()
            .find(|row| row.repo.key() == source.key() && row.path == path);
        if let Some(row) = read {
            return Ok(row.clone());
        }
        let cited = self.cited_path(source, path);
        if self.freshness == Freshness::Offline {
            return Err(ScoutError::LiveRequired {
                what: format!("evidence {cited}, which is not a candidate policy file,"),
            }
            .into());
        }
        let marker = lock(&self.services.store).cached_policy_file(source, POLICY_SNAPSHOT_PATH)?;
        let commit = match marker {
            Some(marker) if marker.data.status == 200 => marker.data.commit,
            Some(_) => {
                return Err(usage(format!(
                    "evidence {cited} cannot be read: {source} does not exist or is empty (as last listed; if it was created since, run `contrib-scout --fresh policy files {}`)",
                    self.fetch_repo()?
                )))
            }
            None => None,
        };
        let Some(commit) = commit else {
            return Err(usage(format!(
                "evidence {cited} cannot be read: no commit of {source} is known; run `contrib-scout policy files {}`",
                self.fetch_repo()?
            )));
        };
        let wanted = [(source.clone(), commit.clone(), path.to_owned())];
        let answer = policy_service(self.services).files_at(&wanted)?;
        let file = match answer.into_iter().next() {
            Some(FileAt::Found(file)) => file,
            Some(FileAt::Absent) => {
                return Err(usage(format!(
                    "evidence {cited} does not exist in {source} at {}; cite a file of the repository by its exact path (git paths are case-sensitive), or a URL",
                    short(&commit)
                )))
            }
            Some(FileAt::Unreadable) | None => {
                anyhow::bail!("{source}/{path} at {} cannot be read", short(&commit))
            }
        };
        if file.symlink {
            return Err(usage(format!(
                "evidence {cited} is a symbolic link to `{}`; its text is the link target, not a policy: cite the file it points to",
                file.text.trim()
            )));
        }
        let row = found_row(source, &commit, path, file);
        self.other_files.push(row.clone());
        Ok(row)
    }

    fn evidence_from_row(&self, spec: &EvidenceSpec, row: &CachedPolicyFile) -> Result<Evidence> {
        let path = self.cited_path(&row.repo, &row.path);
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
        self.cited_location(&stored.path)
    }

    /// The first of [`EvidenceResolver::locations`]: where a path that is
    /// not a cached candidate is read.
    fn cited_location(&self, path: &str) -> Result<(RepoName, String)> {
        Ok(self
            .locations(path)?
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
        // The same blob at both commits is the same bytes, cut or not.
        let same_blob = matches!((listed_now, listed_then), (Some(now), Some(then)) if now == then);
        self.compare_quote(stored, &row, same_blob)
    }

    /// The quoted lines of `stored`, read again from `row` (the file now),
    /// against the stored excerpt. `same_blob`: the file is byte-identical
    /// at the pinned commit and now.
    fn compare_quote(
        &self,
        stored: &Evidence,
        row: &CachedPolicyFile,
        same_blob: bool,
    ) -> Result<Recheck> {
        let spec = EvidenceSpec {
            path: stored.path.clone(),
            lines: stored.lines,
        };
        let current = match self.evidence_from_row(&spec, row) {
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
        // Existence and content of unquoted entries are compared by blob id
        // (the whole candidate set in `confirm_mark`, any other cited file in
        // `recheck_other`); only quoted bytes are here.
        let (Some(file), Some(range)) = (&row.file, stored.lines) else {
            return Ok(Recheck::Same(current.url));
        };
        let line_count = file.text.as_deref().map_or(0, |text| text.lines().count());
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

    /// `policy confirm`'s guard for a cited file outside the candidate set,
    /// read by path at the current HEAD (`now`) and at the pinned commit
    /// (`then`): both readable regular files with the same blob id (pushed
    /// to `changes` as `owner/repo/PATH: changed` otherwise), and quoted
    /// lines equal to the stored excerpt.
    fn recheck_other(
        &self,
        stored: &Evidence,
        (source, path): (&RepoName, &str),
        (head, pin): (&str, &str),
        (now, then): (&FileAt, &FileAt),
        changes: &mut Vec<String>,
    ) -> Result<Recheck> {
        let changed = |reason: &str| Ok(Recheck::Changed(reason.to_owned()));
        let (now, then) = match (now, then) {
            (FileAt::Unreadable, _) => {
                return changed(&format!("cannot be read at {}", short(head)))
            }
            (_, FileAt::Unreadable) => {
                return changed(&format!("cannot be read at {}", short(pin)))
            }
            (_, FileAt::Absent) => return changed("did not exist at the pinned commit"),
            (FileAt::Absent, _) => return changed("the file no longer exists"),
            (FileAt::Found(now), FileAt::Found(then)) => (now, then),
        };
        if now.symlink || then.symlink {
            return changed(
                "a symbolic link: its text is the link target, not the policy it points to",
            );
        }
        let same_blob = now.oid == then.oid;
        if !same_blob {
            let line = format!("{source}/{path}: changed");
            if !changes.contains(&line) {
                changes.push(line);
            }
        }
        let row = found_row(source, head, path, now.clone());
        self.compare_quote(stored, &row, same_blob)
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
    if let Some(message) = args.note.as_deref().and_then(note_problem) {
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

/// The hint of a `policy confirm` refused because the policy changed or
/// cannot be compared.
const CHANGED_HINT: &str = "the policy changed or cannot be compared, so confirming again fails the same way: read it again with `policy files` (and any other file the mark cites), then record the mark again with `policy set`";

/// The hint of a `policy confirm` refused because evidence is an external URL.
const EXTERNAL_HINT: &str = "external evidence (a URL outside the repository) cannot be re-read, so confirming again fails the same way: re-read it and record the mark again with `policy set`; cite files of the repository as PATH[:LINES] so that `policy confirm` can compare them";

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
        other_files: Vec::new(),
    };
    let fetch_repo = resolver.fetch_repo()?;
    let refuse = |changes: &[String]| -> anyhow::Error {
        ScoutError::Refused {
            message: format!(
                "cannot confirm the mark on {target}: the policy changed or cannot be compared ({}); read the policy again with `contrib-scout policy files {fetch_repo}` and record it with `policy set`",
                changes.join("; ")
            ),
            hint: CHANGED_HINT,
        }
        .into()
    };

    let external: Vec<String> = stored
        .evidence
        .iter()
        .filter(|evidence| is_url(&evidence.path))
        .map(evidence_label)
        .collect();
    if !external.is_empty() {
        // URLs of files in the target's own policy sources have a citation
        // `policy confirm` can re-read: name it, ready to paste.
        let replacements: Vec<String> = stored
            .evidence
            .iter()
            .filter(|evidence| is_url(&evidence.path))
            .filter_map(|evidence| {
                let (_, _, citation) = blob_citation(&evidence.path, evidence.lines, target)?;
                Some(format!(
                    "--evidence {} for {}",
                    spec_label(&citation),
                    evidence.path
                ))
            })
            .collect();
        let replace = if replacements.is_empty() {
            String::new()
        } else {
            format!(
                "; these URLs name files `policy confirm` can re-read, so record the mark with their citations instead: {}",
                replacements.join(", ")
            )
        };
        return Err(ScoutError::Refused {
            message: format!(
                "cannot confirm the mark on {target}: its external evidence cannot be re-read ({}); re-read it and record the mark again with `policy set`{replace}",
                external.join(", ")
            ),
            hint: EXTERNAL_HINT,
        }
        .into());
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

    // Cited files outside the candidate set: read by path at HEAD and at
    // the commit they are pinned to, all in one query.
    let mut asked_files: Vec<(RepoName, String, String)> = Vec::new();
    let mut ask = |wanted: (RepoName, String, String)| match asked_files
        .iter()
        .position(|asked| asked == &wanted)
    {
        Some(slot) => slot,
        None => {
            asked_files.push(wanted);
            asked_files.len() - 1
        }
    };
    // Per evidence entry: `None` for a candidate; else the HEAD and pinned
    // commits and their slots in `asked_files`, or why it cannot be read.
    let mut other_slots = Vec::new();
    for entry in &stored.evidence {
        let (source, path) = resolver.cited_source(entry)?;
        if is_candidate_path(&path) {
            other_slots.push(None);
            continue;
        }
        let head = fetch
            .sources
            .iter()
            .find(|s| s.repo.key() == source.key() && s.exists)
            .and_then(|s| s.commit.clone());
        // Its own permalink names the commit it was quoted at.
        let pin = parse_pinned_url(&entry.url)
            .filter(|(repo, _, pinned)| repo.key() == source.key() && *pinned == path)
            .map(|(_, commit, _)| commit);
        // A source pinned to several commits is refused above: not read.
        let one_commit = sources
            .iter()
            .position(|s| s.key() == source.key())
            .is_some_and(|i| pinned[i].len() == 1);
        if pin.is_some() && !one_commit {
            other_slots.push(Some(Err(format!(
                "cannot be compared: the evidence of {source} is pinned to several commits"
            ))));
            continue;
        }
        other_slots.push(Some(match (head, pin) {
            (Some(head), Some(pin)) => {
                let head_slot = ask((source.clone(), head.clone(), path.clone()));
                let pin_slot = ask((source.clone(), pin.clone(), path.clone()));
                Ok(((head, pin), (head_slot, pin_slot)))
            }
            (None, _) => Err(format!("cannot be read: {source} has no readable HEAD")),
            (_, None) => Err(format!(
                "its permalink is not pinned to a commit of {source}"
            )),
        }));
    }
    let files = service.files_at(&asked_files)?;

    let mut evidence = Vec::new();
    for (entry, other) in stored.evidence.iter().zip(&other_slots) {
        let (source, path) = resolver.cited_source(entry)?;
        let listings = sources
            .iter()
            .position(|s| s.key() == source.key())
            .and_then(|i| compared[i]);
        let recheck = match other {
            None => resolver.recheck(entry, &fetch, listings)?,
            Some(Err(reason)) => Recheck::Changed(reason.clone()),
            Some(Ok(((head, pin), (head_slot, pin_slot)))) => resolver.recheck_other(
                entry,
                (&source, &path),
                (head, pin),
                (&files[*head_slot], &files[*pin_slot]),
                &mut changes,
            )?,
        };
        match recheck {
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
    // One unreadable row must not hide every other mark: list the readable
    // ones and name the rest (gates and candidates still fail closed on it).
    let (marks, unreadable) = store.marks_tolerant()?;
    let marks: Vec<PolicyMark> = marks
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
    let mut report = Report::new(mark_entries(&marks, now)?).human(human);
    for skipped in &unreadable {
        // Only a target `policy set` takes can be recorded again.
        let named = skipped
            .target
            .as_deref()
            .filter(|target| target.parse::<MarkTarget>().is_ok());
        report.meta.warn(match named {
            Some(target) => format!(
                "the policy mark on {target} cannot be read, so it is not listed ({}); gates and candidates fail closed on it until it is recorded again with `contrib-scout policy set {target}`",
                skipped.error
            ),
            None => format!(
                "a policy mark whose stored target {} cannot be read, so it is not listed ({}); `policy set` cannot name that target to record it again",
                skipped.target.as_deref().map_or_else(
                    || "is not text".to_owned(),
                    |target| format!("{target:?} is not a repository or organization")
                ),
                skipped.error
            ),
        });
        report.meta.partial = true;
    }
    Ok(report)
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
        seed_mark_warned(h, specs).0
    }

    /// [`seed_mark`], with the warnings resolving the evidence gave.
    fn seed_mark_warned(h: &Harness, specs: &[&str]) -> (PolicyMark, Vec<String>) {
        let target = target();
        let mut resolver = EvidenceResolver {
            services: &h.services,
            target: &target,
            freshness: Freshness::Default,
            fetched: false,
            warnings: Vec::new(),
            other_files: Vec::new(),
        };
        let specs: Vec<EvidenceSpec> = specs.iter().map(|spec| spec.parse().unwrap()).collect();
        let evidence = resolver.resolve_all(&specs).unwrap();
        let warnings = resolver.warnings;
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
        let stored = lock(&h.services.store).mark(&mark.target).unwrap().unwrap();
        (stored, warnings)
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
            matches!(
                ScoutError::find(&error),
                Some(ScoutError::Usage(_) | ScoutError::Refused { .. })
            ),
            "{error:#}"
        );
        format!("{error:#}")
    }

    /// The refusal message and hint of a confirm refused on what it read.
    fn refused(result: Result<Confirmed>) -> (String, String) {
        let error = result.err().expect("confirm must refuse");
        let Some(scout @ ScoutError::Refused { .. }) = ScoutError::find(&error) else {
            panic!("expected a refusal: {error:#}");
        };
        assert_eq!(scout.code(), "usage");
        assert_eq!(scout.exit_code(), 2);
        assert!(!scout.hint().contains("fix the arguments"), "{error:#}");
        (format!("{error:#}"), scout.hint().into_owned())
    }

    const LLM: &str = "docs/devel/llm-usage.rst";
    const LLM_TEXT: &str = "LLM usage\n=========\nLarge LLM-written contributions are not allowed.\nUse an AI-used-for: trailer.\n";

    /// One answer of `GitHubPolicyFiles::files_at`.
    enum At<'a> {
        Found(&'a str),
        Link(&'a str),
        Absent,
        Unreadable,
    }

    /// The answer of `GitHubPolicyFiles::files_at` for `path`, one entry per
    /// commit asked, in order.
    fn expect_files(fixture: &FixtureTransport, path: &str, answers: &[At<'_>]) {
        let name = path.rsplit('/').next().unwrap();
        let entry = |text: &str, mode: u32| json!({"name": name, "type": "blob", "mode": mode, "oid": oid(name, text)});
        let blob = |text: &str| json!({"oid": oid(name, text), "byteSize": text.len(), "isTruncated": false, "text": text});
        let commit = json!({"__typename": "Commit"});
        let mut data = Map::new();
        let mut errors = Vec::new();
        for (slot, answer) in answers.iter().enumerate() {
            let value = match answer {
                At::Found(text) => {
                    json!({"commit": commit, "dir": {"__typename": "Tree", "entries": [entry(text, 0o100644)]},
                                          "file": blob(text)})
                }
                At::Link(target) => {
                    json!({"commit": commit, "dir": {"__typename": "Tree", "entries": [entry(target, 0o120000)]},
                                           "file": blob(target)})
                }
                At::Absent => {
                    json!({"commit": commit, "dir": {"__typename": "Tree", "entries": []}, "file": null})
                }
                At::Unreadable => {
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

    /// The variables of the last GraphQL request.
    fn last_graphql(h: &Harness) -> Value {
        match h.fixture.requests().last() {
            Some(Recorded::Graphql { variables, .. }) => variables.clone(),
            other => panic!("expected a GraphQL request last: {other:?}"),
        }
    }

    fn resolve(h: &Harness, spec: &str, freshness: Freshness) -> Result<Evidence> {
        let target = target();
        let mut resolver = EvidenceResolver {
            services: &h.services,
            target: &target,
            freshness,
            fetched: false,
            warnings: Vec::new(),
            other_files: Vec::new(),
        };
        resolver.resolve(&spec.parse().unwrap())
    }

    fn widget() -> RepoName {
        "acme/widget".parse().unwrap()
    }

    #[test]
    fn any_repository_file_is_quoted_and_pinned_to_the_snapshot_commit() {
        let h = harness();
        script(&h.fixture, OLD, &[("CONTRIBUTING.md", CONTRIB)]);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let mark = seed_mark(
            &h,
            &[
                "docs/devel/llm-usage.rst:3",
                "./docs/devel/llm-usage.rst:4",
                "CONTRIBUTING.md:2",
            ],
        );
        // 3 for the snapshot, 1 for the cited file (read once for both quotes).
        assert_eq!(h.services.gateway.metrics().requests, 4);
        let requests = h.fixture.requests();
        let Some(Recorded::Graphql { variables, .. }) = requests.get(3) else {
            panic!("expected the file query fourth: {requests:?}")
        };
        assert_eq!(variables["o0"], json!("acme"));
        assert_eq!(variables["n0"], json!("widget"));
        assert_eq!(variables["f0"], json!(format!("{OLD}:{LLM}")));
        assert_eq!(variables["d0"], json!(format!("{OLD}:docs/devel")));
        assert_eq!(
            mark.evidence[0],
            Evidence {
                path: LLM.into(),
                lines: Some("3".parse().unwrap()),
                url: pinned_url(&widget(), OLD, LLM),
                excerpt: "Large LLM-written contributions are not allowed.".into(),
            }
        );
        assert_eq!(mark.evidence[1].path, LLM);
        assert_eq!(mark.evidence[1].excerpt, "Use an AI-used-for: trailer.");
        assert!(mark.evidence[2].url.contains(OLD));
        // Nothing to warn about: the repository is cited.
        assert!(unpinned_sources(&h.services, &widget(), &mark.evidence)
            .unwrap()
            .is_empty());
    }

    /// A resolver as `policy set --fresh` builds it.
    fn fresh_resolver<'a>(h: &'a Harness, target: &'a MarkTarget) -> EvidenceResolver<'a> {
        EvidenceResolver {
            services: &h.services,
            target,
            freshness: Freshness::Fresh,
            fetched: false,
            warnings: Vec::new(),
            other_files: Vec::new(),
        }
    }

    /// The commit of an evidence permalink.
    fn pinned_commit(evidence: &Evidence) -> String {
        parse_pinned_url(&evidence.url).unwrap().1
    }

    #[test]
    fn a_repository_file_takes_the_refresh_before_it_is_read() {
        // Cached at OLD; HEAD has since moved to NEW and gained AI_POLICY.rst.
        // The other file is read after the one refresh, so a candidate first
        // seen at NEW is pinned to the same commit as the file cited before it.
        let h = harness();
        seed(&h, &[("CONTRIBUTING.md", CONTRIB)], &["CONTRIBUTING.md:2"]);
        let target = target();
        let mut resolver = fresh_resolver(&h, &target);
        script(
            &h.fixture,
            NEW,
            &[("CONTRIBUTING.md", CONTRIB), ("AI_POLICY.rst", "No AI.\n")],
        );
        // AI_POLICY.rst is no exact candidate path: its text comes separately.
        h.fixture.expect_graphql(ApiResponse::json(
            200,
            &json!({"data": {"s0": {"b0": {"oid": oid("AI_POLICY.rst", "No AI.\n"),
                "byteSize": 7, "isTruncated": false, "text": "No AI.\n"}}}}),
        ));
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let other = resolver
            .resolve(&"docs/devel/llm-usage.rst:3".parse().unwrap())
            .unwrap();
        let candidate = resolver
            .resolve(&"AI_POLICY.rst:1".parse().unwrap())
            .unwrap();
        h.fixture.assert_drained();
        assert_eq!(pinned_commit(&other), pinned_commit(&candidate));
        assert_eq!(pinned_commit(&other), NEW);
        assert_eq!(candidate.excerpt, "No AI.");
        // A second citation of the file is served from the same read.
        let again = resolver
            .resolve(&"docs/devel/llm-usage.rst:4".parse().unwrap())
            .unwrap();
        assert_eq!(pinned_commit(&again), NEW);
        h.fixture.assert_drained();
    }

    #[test]
    fn a_set_takes_its_one_refresh_before_any_evidence_is_quoted() {
        // Cached at OLD; HEAD moved to NEW. A candidate cited first must not
        // be quoted from the old snapshot when a later citation refreshes it.
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        let target = target();
        let mut resolver = fresh_resolver(&h, &target);
        script(&h.fixture, NEW, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let specs: Vec<EvidenceSpec> = ["CONTRIBUTING.md:2", "docs/devel/llm-usage.rst:3"]
            .iter()
            .map(|spec| spec.parse().unwrap())
            .collect();
        let evidence = resolver.resolve_all(&specs).unwrap();
        h.fixture.assert_drained();
        assert_eq!(pinned_commit(&evidence[0]), NEW);
        assert_eq!(pinned_commit(&evidence[1]), NEW);

        // A candidate first, then a candidate the cache lacks: one refresh
        // before both, never between them.
        let h = harness();
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        let mut resolver = fresh_resolver(&h, &target);
        let added: Files<'_> = &[("CONTRIBUTING.md", CONTRIB), ("AI_POLICY.rst", "No AI.\n")];
        script(&h.fixture, NEW, added);
        h.fixture.expect_graphql(ApiResponse::json(
            200,
            &json!({"data": {"s0": {"b0": {"oid": oid("AI_POLICY.rst", "No AI.\n"),
                "byteSize": 7, "isTruncated": false, "text": "No AI.\n"}}}}),
        ));
        let specs: Vec<EvidenceSpec> = ["CONTRIBUTING.md:2", "AI_POLICY.rst:1"]
            .iter()
            .map(|spec| spec.parse().unwrap())
            .collect();
        let evidence = resolver.resolve_all(&specs).unwrap();
        h.fixture.assert_drained();
        assert_eq!(pinned_commit(&evidence[0]), NEW);
        assert_eq!(pinned_commit(&evidence[1]), NEW);

        // Every citation cached and fresh enough by default: no request.
        let h = harness();
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        let requests = h.fixture.request_count();
        let mut resolver = EvidenceResolver {
            freshness: Freshness::Default,
            ..fresh_resolver(&h, &target)
        };
        let specs: Vec<EvidenceSpec> = ["CONTRIBUTING.md:2", "AI_POLICY.md"]
            .iter()
            .map(|spec| spec.parse().unwrap())
            .collect();
        resolver.resolve_all(&specs).unwrap();
        assert_eq!(h.fixture.request_count(), requests);
    }

    #[test]
    fn an_org_repository_file_is_read_from_the_org_source() {
        let h = harness();
        let org: Files<'_> = &[("CONTRIBUTING.md", "Org rules.\n")];
        let repo: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        script_sources(&h.fixture, Some((ORG_SHA, org)), (OLD, repo), &[]);
        expect_files(&h.fixture, "docs/ai.md", &[At::Found("No AI.\n")]);
        let mark = seed_mark(&h, &["CONTRIBUTING.md:2", "acme/.github/docs/ai.md:1"]);
        let variables = last_graphql(&h);
        assert_eq!(variables["n0"], json!(".github"));
        assert_eq!(variables["f0"], json!(format!("{ORG_SHA}:docs/ai.md")));
        assert_eq!(mark.evidence[1].path, "acme/.github/docs/ai.md");
        assert_eq!(
            mark.evidence[1].url,
            format!("https://github.com/acme/.github/blob/{ORG_SHA}/docs/ai.md")
        );
        assert_eq!(mark.evidence[1].excerpt, "No AI.");
    }

    #[test]
    fn a_repository_file_that_cannot_be_quoted_is_refused_by_set() {
        let usage_message = |result: Result<Evidence>| {
            let error = result.expect_err("set must refuse");
            assert!(
                matches!(ScoutError::find(&error), Some(ScoutError::Usage(_))),
                "{error:#}"
            );
            format!("{error:#}")
        };
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];

        let h = harness();
        script(&h.fixture, OLD, files);
        expect_files(&h.fixture, LLM, &[At::Absent]);
        let message = usage_message(resolve(
            &h,
            "docs/devel/llm-usage.rst:3",
            Freshness::Default,
        ));
        assert!(
            message.contains(&format!(
                "{LLM} does not exist in acme/widget at {}",
                short(OLD)
            )),
            "{message}"
        );

        let h = harness();
        script(&h.fixture, OLD, files);
        expect_files(&h.fixture, LLM, &[At::Link("../../POLICY.md")]);
        let message = usage_message(resolve(&h, "docs/devel/llm-usage.rst", Freshness::Default));
        assert!(
            message.contains("symbolic link to `../../POLICY.md`"),
            "{message}"
        );

        // Lines past the end are refused as for candidate files.
        let h = harness();
        script(&h.fixture, OLD, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let message = usage_message(resolve(
            &h,
            "docs/devel/llm-usage.rst:9",
            Freshness::Default,
        ));
        assert!(message.contains("past the end of the file"), "{message}");

        // GitHub cannot read it: an error, not a usage error.
        let h = harness();
        script(&h.fixture, OLD, files);
        expect_files(&h.fixture, LLM, &[At::Unreadable]);
        let error = resolve(&h, "docs/devel/llm-usage.rst:3", Freshness::Default)
            .err()
            .unwrap();
        assert!(ScoutError::find(&error).is_none(), "{error:#}");
        assert!(format!("{error:#}").contains("cannot be read"), "{error:#}");
        h.fixture.assert_drained();

        // The org's .github does not exist: nothing to read, no request.
        let h = harness();
        script(&h.fixture, OLD, files);
        let message = usage_message(resolve(&h, "acme/.github/docs/ai.md:1", Freshness::Default));
        assert!(
            message.contains(
                "evidence acme/.github/docs/ai.md cannot be read: acme/.github does not exist or is empty"
            ),
            "{message}"
        );
        assert!(
            message.contains("run `contrib-scout --fresh policy files acme/widget`"),
            "{message}"
        );
        h.fixture.assert_drained();

        // Paths that leave the repository: refused before any request.
        let h = harness();
        for path in [
            "../secret.md:1",
            "/etc/passwd",
            "docs//x.md",
            "docs/",
            "docs/./x.md:1",
            "docs/.",
            "acme/.github/./x.md",
        ] {
            let message = usage_message(resolve(&h, path, Freshness::Default));
            assert!(message.contains("not a repository path"), "{message}");
        }
        assert_eq!(h.fixture.request_count(), 0);

        // A missing candidate path is not read as an arbitrary file.
        let h = harness();
        script(&h.fixture, OLD, files);
        let message = usage_message(resolve(&h, "docs/ai_policy.rst:1", Freshness::Default));
        assert!(
            message.contains("not among the policy files cached"),
            "{message}"
        );
        h.fixture.assert_drained();

        // Offline: the file cannot be read without a request.
        let h = harness();
        seed(&h, files, &["CONTRIBUTING.md:2"]);
        let requests = h.fixture.request_count();
        let error = resolve(&h, "docs/devel/llm-usage.rst:3", Freshness::Offline)
            .err()
            .unwrap();
        assert!(
            matches!(
                ScoutError::find(&error),
                Some(ScoutError::LiveRequired { .. })
            ),
            "{error:#}"
        );
        assert_eq!(h.fixture.request_count(), requests);
    }

    #[test]
    fn a_cited_repository_file_is_confirmed_by_its_blob() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        script(&h.fixture, OLD, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let seeded = seed_mark(&h, &["docs/devel/llm-usage.rst:3", "CONTRIBUTING.md:2"]);

        // HEAD moved; the cited file did not.
        script_confirm(&h.fixture, NEW, files, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT), At::Found(LLM_TEXT)]);
        let confirmed = confirm(&h, None).unwrap();
        h.fixture.assert_drained();
        // 4 to seed; 3 for the live fetch, 1 listing, 1 for the cited file.
        assert_eq!(h.services.gateway.metrics().requests, 9);
        let variables = last_graphql(&h);
        assert_eq!(variables["f0"], json!(format!("{NEW}:{LLM}")));
        assert_eq!(variables["f1"], json!(format!("{OLD}:{LLM}")));
        let entry = &confirmed.mark.evidence[0];
        assert_eq!(entry.url, pinned_url(&widget(), NEW, LLM));
        assert_eq!(
            (&entry.path, entry.lines, &entry.excerpt),
            (
                &seeded.evidence[0].path,
                seeded.evidence[0].lines,
                &seeded.evidence[0].excerpt
            )
        );

        // At the same commit the file is read once.
        script_moved(&h.fixture, None, (NEW, None), &[]);
        expect_listings(&h.fixture, &[Some((files, &[]))]);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let confirmed = confirm(&h, None).unwrap();
        h.fixture.assert_drained();

        // Changed later, outside the quoted line too: refused, mark kept.
        let edited = LLM_TEXT.replace("LLM usage\n", "LLM usage policy\n");
        script_confirm(&h.fixture, NEWER, files, files);
        expect_files(&h.fixture, LLM, &[At::Found(&edited), At::Found(LLM_TEXT)]);
        let (message, hint) = refused(confirm(&h, None));
        assert!(
            message.contains(&format!("acme/widget/{LLM}: changed")),
            "{message}"
        );
        assert!(hint.contains("policy set"), "{hint}");
        h.fixture.assert_drained();
        assert_eq!(stored(&h), Some(confirmed.mark));
    }

    #[test]
    fn evidence_pinned_to_several_commits_is_refused() {
        // One source, two commits: nothing says which one the mark was read
        // at, so no listing is compared and the mark is kept as it was.
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        script(&h.fixture, OLD, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let mut mark = seed_mark(&h, &["CONTRIBUTING.md:2", "docs/devel/llm-usage.rst:3"]);
        mark.evidence[1].url = pinned_url(&widget(), NEW, LLM);
        lock(&h.services.store).put_mark(&mark).unwrap();
        let mark = stored(&h).unwrap();
        // The live fetch only: no listing, no file read.
        script(&h.fixture, NEWER, files);
        let (message, _) = refused(confirm(&h, None));
        assert!(
            message.contains("acme/widget: the evidence is pinned to several commits"),
            "{message}"
        );
        h.fixture.assert_drained();
        assert_eq!(stored(&h), Some(mark));
    }

    #[test]
    fn a_cited_repository_file_that_is_gone_or_unreadable_is_refused() {
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        let seeded = |h: &Harness| {
            script(&h.fixture, OLD, files);
            expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
            seed_mark(h, &["docs/devel/llm-usage.rst:3", "CONTRIBUTING.md:2"])
        };
        let cases: [(At<'_>, At<'_>, &str); 4] = [
            (
                At::Absent,
                At::Found(LLM_TEXT),
                "docs/devel/llm-usage.rst:3: the file no longer exists",
            ),
            (
                At::Link("../README.md"),
                At::Found(LLM_TEXT),
                "docs/devel/llm-usage.rst:3: a symbolic link",
            ),
            (
                At::Found(LLM_TEXT),
                At::Unreadable,
                "docs/devel/llm-usage.rst:3: cannot be read at 111111111111",
            ),
            (
                At::Found(LLM_TEXT),
                At::Absent,
                "docs/devel/llm-usage.rst:3: did not exist at the pinned commit",
            ),
        ];
        for (now, then, expected) in cases {
            let h = harness();
            let mark = seeded(&h);
            script_confirm(&h.fixture, NEW, files, files);
            expect_files(&h.fixture, LLM, &[now, then]);
            let (message, _) = refused(confirm(&h, None));
            assert!(message.contains(expected), "{expected}: {message}");
            h.fixture.assert_drained();
            assert_eq!(stored(&h), Some(mark));
            assert_eq!(history(&h), [MarkAction::Set]);
        }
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
            other_files: Vec::new(),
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
        let (message, hint) = refused(confirm(&h, None));
        assert!(
            message.contains(
                "cannot confirm the mark on acme/widget: its external evidence cannot be re-read (https://widget.example/ai)"
            ),
            "{message}"
        );
        assert!(
            message.contains("re-read it and record the mark again with `policy set`"),
            "{message}"
        );
        // Not the changed-policy remedy, which would record the same mark.
        assert!(!message.contains("policy files"), "{message}");
        assert!(
            hint.contains("external evidence")
                && hint.contains("cannot be re-read")
                && hint.contains("re-read it and record the mark again with `policy set`"),
            "{hint}"
        );
        assert_eq!(h.fixture.request_count(), 0);
        assert_eq!(stored(&h), Some(mark));
    }

    #[test]
    fn blob_urls_of_policy_sources_map_to_their_citation() {
        let repo = target();
        let org: MarkTarget = "acme".parse().unwrap();
        let cite = |url: &str, lines: Option<&str>, target: &MarkTarget| {
            blob_citation(url, lines.map(|l| l.parse().unwrap()), target)
                .map(|(source, reference, spec)| (source.to_string(), reference, spec_label(&spec)))
        };
        let some = |source: &str, reference: &str, label: &str| {
            Some((source.to_owned(), reference.to_owned(), label.to_owned()))
        };
        for (url, lines, expected) in [
            (
                "https://github.com/acme/widget/blob/main/docs/CONTRIBUTE.md#L356-L358",
                None,
                some("acme/widget", "main", "docs/CONTRIBUTE.md:356-358"),
            ),
            (
                "https://github.com/Acme/Widget/blob/1111111/CONTRIBUTING.md#L7",
                None,
                some("acme/widget", "1111111", "CONTRIBUTING.md:7"),
            ),
            (
                "https://www.github.com/acme/widget/blob/main/a/b.md?plain=1#L2C3-L4C1",
                None,
                some("acme/widget", "main", "a/b.md:2-4"),
            ),
            (
                "https://github.com/acme/widget/blob/main/AI.md",
                Some("5-6"),
                some("acme/widget", "main", "AI.md:5-6"),
            ),
            (
                "https://github.com/acme/widget/blob/main/AI.md#readme",
                None,
                some("acme/widget", "main", "AI.md"),
            ),
            (
                "https://github.com/acme/.github/blob/main/CONTRIBUTING.md#L1-L2",
                None,
                some("acme/.github", "main", "acme/.github/CONTRIBUTING.md:1-2"),
            ),
            // Not a file of a policy source of acme/widget, or not a file URL.
            (
                "https://github.com/acme/book/blob/main/ai.md#L1",
                None,
                None,
            ),
            (
                "https://github.com/other/widget/blob/main/ai.md",
                None,
                None,
            ),
            ("https://github.com/acme/widget/tree/main/docs", None, None),
            ("https://github.com/acme/widget/blob/main/", None, None),
            (
                "https://github.com/acme/widget/blob/main/../x.md",
                None,
                None,
            ),
            ("https://example.org/acme/widget/blob/main/x.md", None, None),
            ("https://github.com/acme/widget/pull/3", None, None),
            // A repository path that would read back as the org's file.
            (
                "https://github.com/acme/widget/blob/main/acme/.github/CONTRIBUTING.md#L1",
                None,
                None,
            ),
            (
                "https://github.com/acme/widget/blob/main/ACME/.GITHUB/x.md",
                None,
                None,
            ),
            // The org's own file under that path keeps its full citation.
            (
                "https://github.com/acme/.github/blob/main/acme/.github/x.md",
                None,
                some("acme/.github", "main", "acme/.github/acme/.github/x.md"),
            ),
        ] {
            assert_eq!(cite(url, lines, &repo), expected, "{url}");
        }
        // An org mark cites its `.github` files by their path.
        assert_eq!(
            cite(
                "https://github.com/acme/.github/blob/main/CONTRIBUTING.md#L1",
                None,
                &org
            ),
            some("acme/.github", "main", "CONTRIBUTING.md:1")
        );
        assert_eq!(
            cite("https://github.com/acme/widget/blob/main/x.md", None, &org),
            None
        );
        // In an org mark, `acme/.github/PATH` reads as PATH: no citation.
        assert_eq!(
            cite(
                "https://github.com/acme/.github/blob/main/acme/.github/x.md",
                None,
                &org
            ),
            None
        );
    }

    #[test]
    fn a_same_repository_blob_url_is_cited_as_its_file_and_confirms() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        cache_snapshot(&h, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let url = format!("https://github.com/acme/widget/blob/main/{LLM}#L3-L4");
        let (seeded, warnings) = seed_mark_warned(
            &h,
            &[
                &url,
                "https://github.com/acme/widget/blob/main/CONTRIBUTING.md#L2",
            ],
        );
        assert_eq!(
            seeded.evidence[0],
            Evidence {
                path: LLM.into(),
                lines: Some("3-4".parse().unwrap()),
                url: pinned_url(&widget(), OLD, LLM),
                excerpt:
                    "Large LLM-written contributions are not allowed.\nUse an AI-used-for: trailer."
                        .into(),
            }
        );
        assert_eq!(seeded.evidence[1].path, "CONTRIBUTING.md");
        assert_eq!(seeded.evidence[1].excerpt, "No AI-generated pull requests.");
        assert_eq!(warnings.len(), 2, "{warnings:#?}");
        assert_eq!(
            warnings[0],
            format!(
                "--evidence {url} is a file of acme/widget: recorded as --evidence {LLM}:3-4, quoted from the current snapshot of acme/widget at {}, not from `main`; check that the excerpt is the text you meant",
                short(OLD)
            )
        );

        // The converted mark is confirmed like one cited by path.
        script_confirm(&h.fixture, NEW, files, files);
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT), At::Found(LLM_TEXT)]);
        let confirmed = confirm(&h, None).unwrap();
        h.fixture.assert_drained();
        assert_eq!(
            confirmed.mark.evidence[0].url,
            pinned_url(&widget(), NEW, LLM)
        );
    }

    #[test]
    fn a_blob_url_that_cannot_be_cited_is_kept_as_a_url() {
        let h = harness();
        let files: Files<'_> = &[("CONTRIBUTING.md", CONTRIB)];
        cache_snapshot(&h, files);
        expect_files(&h.fixture, "docs/gone.md", &[At::Absent]);
        let too_long = "https://github.com/acme/widget/blob/main/CONTRIBUTING.md#L1-L4";
        let gone = "https://github.com/acme/widget/blob/main/docs/gone.md#L1";
        let elsewhere = "https://github.com/acme/book/blob/main/ai.md#L1";
        let (seeded, warnings) = seed_mark_warned(&h, &[too_long, gone, elsewhere]);
        let paths: Vec<&str> = seeded.evidence.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, [too_long, gone, elsewhere]);
        assert!(seeded.evidence.iter().all(|e| e.excerpt.is_empty()));
        let kept: Vec<&String> = warnings
            .iter()
            .filter(|w| w.contains("recorded as a URL"))
            .collect();
        assert_eq!(kept.len(), 2, "{warnings:#?}");
        assert!(
            kept[0].starts_with(&format!(
                "--evidence {too_long} is a file of acme/widget, but it could not be cited as --evidence CONTRIBUTING.md:1-4 (evidence CONTRIBUTING.md:1-4 spans 4 lines; quote at most 3)"
            )),
            "{}",
            kept[0]
        );
        assert!(
            kept[1].contains("could not be cited as --evidence docs/gone.md:1 (evidence docs/gone.md does not exist"),
            "{}",
            kept[1]
        );
        // A URL elsewhere is not converted at all.
        assert!(!warnings
            .iter()
            .any(|w| w.starts_with(&format!("--evidence {elsewhere}"))));
    }

    /// A blob URL of a candidate the repository's snapshot lists as absent
    /// is kept as a URL, never recorded as the absent citation.
    #[test]
    fn a_blob_url_of_a_file_listed_as_absent_is_kept_as_a_url() {
        let h = harness();
        cache_snapshot(&h, &[("CONTRIBUTING.md", CONTRIB)]);
        let url = "https://github.com/acme/widget/blob/main/AI_POLICY.md";
        let (seeded, warnings) = seed_mark_warned(&h, &[url]);
        assert_eq!(seeded.evidence[0].path, url);
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains(
                "could not be cited as --evidence AI_POLICY.md (AI_POLICY.md does not exist in acme/widget as last listed); recorded as a URL"
            ),
            "{}",
            warnings[0]
        );
    }

    const ORG_CONTRIB: &str = "ORG one\nORG two\n";

    /// A blob URL of the repository's own file is never cited as the org's
    /// file of that name, which a plain path falls back to when the
    /// repository's snapshot has no row for it.
    #[test]
    fn a_repository_blob_url_is_never_cited_as_the_org_file_when_only_the_org_is_cached() {
        // Only acme/.github is cached (by a fetch of acme/other).
        let h = harness();
        h.fixture.expect_get(
            ORG_HEAD,
            ApiResponse::new(200, ORG_SHA).with_etag(&format!("\"{ORG_SHA}\"")),
        );
        h.fixture.expect_get(
            "/repos/acme/other/commits/HEAD",
            ApiResponse::new(200, OLD).with_etag(&format!("\"{OLD}\"")),
        );
        let mut data = Map::new();
        for (slot, files) in [&[("CONTRIBUTING.md", ORG_CONTRIB)][..], &[]]
            .into_iter()
            .enumerate()
        {
            let mut listing = trees(files, &[]);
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
        h.fixture
            .expect_graphql(ApiResponse::json(200, &json!({ "data": data })));
        policy_service(&h.services)
            .fetch_report(&RepoName::new("acme", "other").unwrap(), Freshness::Default)
            .unwrap();
        h.fixture.assert_drained();
        assert!(lock(&h.services.store)
            .cached_policy_file(&widget(), "CONTRIBUTING.md")
            .unwrap()
            .is_none());
        let url = "https://github.com/acme/widget/blob/main/CONTRIBUTING.md#L2";
        let (seeded, warnings) = seed_mark_warned(&h, &[url]);
        assert_eq!(seeded.evidence[0].path, url);
        assert_eq!(seeded.evidence[0].url, url);
        assert!(seeded.evidence[0].excerpt.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains(
                "could not be cited as --evidence CONTRIBUTING.md:2 (the snapshot of acme/widget has no such file, so that citation reads the file of acme/.github); recorded as a URL"
            ),
            "{}",
            warnings[0]
        );
    }

    /// As above with the repository's snapshot cached, without the file: a
    /// candidate matched by its stem has no absent row, and the org has it.
    #[test]
    fn a_repository_blob_url_of_a_stem_candidate_is_never_cited_as_the_org_file() {
        let h = harness();
        script_sources(
            &h.fixture,
            Some((ORG_SHA, &[("CONTRIBUTING.rst", ORG_CONTRIB)])),
            (OLD, &[("CONTRIBUTING.md", CONTRIB)]),
            &[],
        );
        // CONTRIBUTING.rst is no exact candidate path: its text comes separately.
        h.fixture.expect_graphql(ApiResponse::json(
            200,
            &json!({"data": {"s0": {"b0": {"oid": oid("CONTRIBUTING.rst", ORG_CONTRIB),
                "byteSize": ORG_CONTRIB.len(), "isTruncated": false, "text": ORG_CONTRIB}}}}),
        ));
        policy_service(&h.services)
            .fetch_report(&widget(), Freshness::Default)
            .unwrap();
        h.fixture.assert_drained();
        let url = "https://github.com/acme/widget/blob/main/CONTRIBUTING.rst#L2";
        let (seeded, warnings) = seed_mark_warned(&h, &[url]);
        assert_eq!(seeded.evidence[0].path, url);
        assert!(seeded.evidence[0].excerpt.is_empty());
        assert!(
            warnings[0].contains("so that citation reads the file of acme/.github")
                && warnings[0].contains("recorded as a URL"),
            "{warnings:#?}"
        );
        // The org's own URL still converts to the org's citation.
        let org_url = "https://github.com/acme/.github/blob/main/CONTRIBUTING.rst#L2";
        let (seeded, _) = seed_mark_warned(&h, &[org_url]);
        assert_eq!(seeded.evidence[0].path, "acme/.github/CONTRIBUTING.rst");
        assert_eq!(seeded.evidence[0].excerpt, "ORG two");
    }

    /// A repository file under `owner/.github/` has no citation: that path
    /// names the org's file, so neither `policy set` nor `policy confirm`
    /// offers it.
    #[test]
    fn a_repository_path_under_the_org_prefix_is_kept_as_a_url() {
        let h = harness();
        script_sources(
            &h.fixture,
            Some((ORG_SHA, &[("CONTRIBUTING.md", ORG_CONTRIB)])),
            (OLD, &[("CONTRIBUTING.md", CONTRIB)]),
            &[],
        );
        policy_service(&h.services)
            .fetch_report(&widget(), Freshness::Default)
            .unwrap();
        h.fixture.assert_drained();
        let url = "https://github.com/acme/widget/blob/main/acme/.github/CONTRIBUTING.md#L1";
        let (seeded, _) = seed_mark_warned(&h, &[url]);
        assert_eq!(seeded.evidence[0].path, url);
        assert!(seeded.evidence[0].excerpt.is_empty());

        let (message, _) = refused(confirm(&h, None));
        assert!(
            !message.contains("record the mark with their citations instead"),
            "{message}"
        );
    }

    /// `policy files acme/widget` at `OLD` holding `files`: the cached
    /// snapshot a later `policy set` reads from.
    fn cache_snapshot(h: &Harness, files: Files<'_>) {
        script(&h.fixture, OLD, files);
        policy_service(&h.services)
            .fetch_report(&widget(), Freshness::Default)
            .unwrap();
        h.fixture.assert_drained();
    }

    /// A conversion never takes the refresh: the other citations keep the
    /// snapshot they would have been read from without it (a refresh only
    /// the conversion wanted could move them to a commit where they no
    /// longer resolve), and without a cached snapshot the URL is kept.
    #[test]
    fn a_blob_url_never_refreshes_the_snapshot_for_the_other_citations() {
        // Nothing cached: kept as a URL, no request, the set goes through.
        let h = harness();
        let url = "https://github.com/acme/widget/blob/main/CONTRIBUTING.md#L2";
        let (seeded, warnings) = seed_mark_warned(&h, &[url]);
        assert_eq!(h.fixture.request_count(), 0);
        assert_eq!(seeded.evidence[0].path, url);
        assert!(
            warnings[0].contains("could not be cited as --evidence CONTRIBUTING.md:2")
                && warnings[0].contains("recorded as a URL"),
            "{warnings:#?}"
        );

        // Cached at OLD (HEAD may have moved since): the plain citation and
        // the converted candidate are both read from it, with no request.
        let h = harness();
        cache_snapshot(&h, &[("CONTRIBUTING.md", CONTRIB)]);
        let before = h.fixture.request_count();
        let (seeded, _) = seed_mark_warned(&h, &["CONTRIBUTING.md:3", url]);
        assert_eq!(h.fixture.request_count(), before);
        assert_eq!(seeded.evidence[0].excerpt, "Disclose AI use.");
        assert_eq!(seeded.evidence[1].path, "CONTRIBUTING.md");
        assert_eq!(
            seeded.evidence[1].url,
            pinned_url(&widget(), OLD, "CONTRIBUTING.md")
        );

        // A converted file outside the candidates is read at the cached
        // snapshot's commit (one request), never refreshing it.
        expect_files(&h.fixture, LLM, &[At::Found(LLM_TEXT)]);
        let llm = format!("https://github.com/acme/widget/blob/main/{LLM}#L3");
        let (seeded, _) = seed_mark_warned(&h, &["CONTRIBUTING.md:3", &llm]);
        assert_eq!(h.fixture.request_count(), before + 1);
        assert_eq!(last_graphql(&h)["f0"], json!(format!("{OLD}:{LLM}")));
        assert_eq!(seeded.evidence[1].url, pinned_url(&widget(), OLD, LLM));
    }

    #[test]
    fn confirm_names_the_citation_of_a_stored_blob_url() {
        let h = harness();
        let url = "https://github.com/acme/widget/blob/main/docs/CONTRIBUTE.md#L356-L358";
        let mark = PolicyMark {
            target: target(),
            stance: Stance::Restricts,
            scope: PolicyScope::default(),
            requirements: Vec::new(),
            evidence: vec![
                Evidence {
                    path: url.into(),
                    lines: None,
                    url: url.into(),
                    excerpt: String::new(),
                },
                Evidence {
                    path: "https://widget.example/ai".into(),
                    lines: None,
                    url: "https://widget.example/ai".into(),
                    excerpt: String::new(),
                },
            ],
            note: "Disclose AI use".into(),
            marked_by: agent("a1"),
            marked_at: at(1),
            expires_at: at(15),
        };
        lock(&h.services.store).put_mark(&mark).unwrap();
        let (message, _) = refused(confirm(&h, None));
        assert!(
            message.ends_with(&format!(
                "; these URLs name files `policy confirm` can re-read, so record the mark with their citations instead: --evidence docs/CONTRIBUTE.md:356-358 for {url}"
            )),
            "{message}"
        );
        assert_eq!(h.fixture.request_count(), 0);
    }

    /// A mark on `target` as `policy set` would build it from these flags.
    fn mark_with(
        target: &str,
        stance: Stance,
        scope: &[&str],
        labels: &[&str],
        requirements: &[&str],
    ) -> PolicyMark {
        let mut policy_scope = PolicyScope::default();
        for setting in scope {
            policy_scope.apply(&setting.parse().unwrap()).unwrap();
        }
        policy_scope.forbidden_labels = labels.iter().map(|l| (*l).to_owned()).collect();
        PolicyMark {
            target: target.parse().unwrap(),
            stance,
            scope: policy_scope,
            requirements: requirements.iter().map(|r| r.parse().unwrap()).collect(),
            evidence: vec![Evidence {
                path: "https://example.org/ai".into(),
                lines: None,
                url: "https://example.org/ai".into(),
                excerpt: String::new(),
            }],
            note: "note".into(),
            marked_by: agent("a1"),
            marked_at: at(1),
            expires_at: at(15),
        }
    }

    fn issue_row(issue: &str, labels: &[&str]) -> (contrib_scout_core::models::IssueRow, Value) {
        (
            contrib_scout_core::models::IssueRow {
                issue: issue.parse().unwrap(),
                title: issue.into(),
                state: contrib_scout_core::models::IssueState::Open,
                labels: labels.iter().map(|l| (*l).to_owned()).collect(),
                assignees: Vec::new(),
                comments: 0,
                created_at: None,
                updated_at: at(1),
                fetched_at: at(1),
            },
            json!({}),
        )
    }

    #[test]
    fn set_warns_when_a_repository_mark_drops_org_rules() {
        let mut store = Store::memory().unwrap();
        // Indexed labels the marks' forbidden labels match, so the label
        // check has nothing to say.
        store
            .save_issues(&[issue_row(
                "acme/widget#1",
                &["good first issue", "help wanted"],
            )])
            .unwrap();
        let org = mark_with(
            "acme",
            Stance::Restricts,
            &[
                "code=disclose",
                "pr_text=human_written",
                "comments=allowed",
                "needs_prior_approval=true",
            ],
            &["good first issue", "help wanted"],
            &["disclose_in_pr", "human_written_replies", "label_pr=ai"],
        );
        let repo = mark_with(
            "acme/widget",
            Stance::Disclose,
            &["pr_text=forbidden"],
            &["Good-First-Issue"],
            &["disclose_in_pr"],
        );
        // No org mark yet: nothing is shadowed.
        assert!(mark_warnings(&store, &repo).is_empty());

        store.put_mark(&org).unwrap();
        let warnings = mark_warnings(&store, &repo);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let warning = &warnings[0];
        for expected in [
            "this repository mark overrides the org mark on acme (restricts)",
            "forbidden label `help wanted`",
            "requirement human_written_replies",
            "requirement label_pr=ai",
            "scope code=disclose",
            "scope needs_prior_approval=true",
            "--forbid-label, --require or --scope",
        ] {
            assert!(warning.contains(expected), "{expected}: {warning}");
        }
        // Kept by the repository mark (the label as gates match it), stricter
        // there (pr_text), or not restrictive (comments=allowed).
        for unexpected in [
            "good first issue",
            "requirement disclose_in_pr",
            "pr_text",
            "comments",
        ] {
            assert!(!warning.contains(unexpected), "{unexpected}: {warning}");
        }

        // A repository mark that keeps every org rule: nothing to warn about.
        let kept = mark_with(
            "acme/widget",
            Stance::Restricts,
            &[
                "code=forbidden",
                "pr_text=human_written",
                "needs_prior_approval=true",
            ],
            &["good first issue", "help wanted"],
            &["disclose_in_pr", "human_written_replies", "label_pr=ai"],
        );
        assert!(mark_warnings(&store, &kept).is_empty());
        // The org mark itself, and repositories of other owners: no warning.
        assert!(mark_warnings(&store, &org).is_empty());
        let other = mark_with("other/widget", Stance::Allows, &[], &[], &[]);
        assert!(mark_warnings(&store, &other).is_empty());
    }

    #[test]
    fn set_warns_when_a_forbidden_label_matches_no_indexed_label() {
        let mut store = Store::memory().unwrap();
        store
            .save_issues(&[
                issue_row("acme/widget#1", &["🌱 good first issue", "bug"]),
                issue_row("acme/widget#2", &["Help Wanted"]),
                issue_row("acme/other#3", &["Good First Issue"]),
            ])
            .unwrap();
        let warn = |target: &str, labels: &[&str]| {
            mark_warnings(
                &store,
                &mark_with(target, Stance::Restricts, &[], labels, &[]),
            )
        };
        // Matched as gates and candidates match labels: no warning.
        assert!(warn("acme/widget", &["help-wanted", "BUG"]).is_empty());
        // Only emoji and case apart: suggested, from this repository only.
        let warnings = warn("acme/widget", &["good first issue"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let warning = &warnings[0];
        assert!(
            warning.contains(
                "--forbid-label `good first issue` matches no label of the 2 indexed issues of acme/widget"
            ),
            "{warning}"
        );
        assert!(warning.contains("`🌱 good first issue`"), "{warning}");
        assert!(!warning.contains("`Good First Issue`"), "{warning}");
        // Nothing similar: no suggestion.
        let warnings = warn("acme/widget", &["documentation"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(!warnings[0].contains("similar"), "{warnings:?}");
        // An org mark is compared with every indexed repository of the org.
        assert!(warn("acme", &["good first issue"]).is_empty());
        let warnings = warn("acme", &["first issue"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("the 3 indexed issues of acme's repositories"),
            "{warnings:?}"
        );
        // Nothing indexed: nothing to compare with, and one notice saying so.
        assert_eq!(
            warn("other/repo", &["good first issue", "help wanted"]),
            ["cannot check --forbid-label: no indexed issues of other/repo; run `contrib-scout sync other/repo` (a later `policy set` checks the labels against them)"]
        );
        assert_eq!(
            warn("other", &["good first issue"]),
            ["cannot check --forbid-label: no indexed issues of other's repositories; run `contrib-scout sync other/REPO` for the repositories it covers (a later `policy set` checks the labels against them)"]
        );
        // No forbidden label: nothing to check, no notice.
        assert!(warn("other/repo", &[]).is_empty());
    }

    #[test]
    fn set_warns_about_a_mark_that_contradicts_itself() {
        let mut store = Store::memory().unwrap();
        store
            .save_issues(&[issue_row("acme/widget#1", &["gfi", "good first issue"])])
            .unwrap();
        let warn = |stance: Stance, scope: &[&str], labels: &[&str], requirements: &[&str]| {
            mark_warnings(
                &store,
                &mark_with("acme/widget", stance, scope, labels, requirements),
            )
        };
        // Each of these contradicts itself, with exactly this warning.
        for (stance, scope, requirements, expected) in [
            (
                Stance::Bans,
                &[][..],
                &["disclose_in_pr", "label_pr=ai"][..],
                "stance bans together with requirement disclose_in_pr, requirement label_pr=ai",
            ),
            (
                Stance::Bans,
                &["code=allowed"],
                &["disclose_in_pr"],
                "stance bans together with scope code=allowed, requirement disclose_in_pr",
            ),
            (
                Stance::Welcomes,
                &["code=forbidden"],
                &[],
                "stance welcomes together with scope code=forbidden",
            ),
            (
                Stance::Allows,
                &["code=forbidden", "pr_text=human_written"],
                &[],
                "stance allows together with scope code=forbidden",
            ),
            (
                Stance::NoneFound,
                &["pr_text=human_written", "needs_prior_approval=true"],
                &[],
                "stance none_found together with scope pr_text=human_written, needs_prior_approval=true",
            ),
            (
                Stance::NoneFound,
                &["comments=allowed"],
                &[],
                "stance none_found together with scope comments=allowed",
            ),
        ] {
            assert_eq!(
                warn(stance.clone(), scope, &[], requirements),
                [format!(
                    "{expected}: the mark contradicts itself; check it against the policy text"
                )],
                "{stance} {scope:?} {requirements:?}"
            );
        }
        // Consistent: no warning.
        assert!(warn(Stance::Allows, &["code=disclose"], &[], &["disclose_in_pr"]).is_empty());
        assert!(warn(Stance::Welcomes, &["code=allowed"], &[], &[]).is_empty());
        assert!(warn(Stance::Restricts, &["code=forbidden"], &[], &[]).is_empty());
        assert!(warn(Stance::Disclose, &["code=forbidden"], &[], &[]).is_empty());
        let warnings = warn(
            Stance::Bans,
            &["code=allowed", "pr_text=allowed", "comments=forbidden"],
            &[],
            &[],
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("stance bans together with scope code=allowed, pr_text=allowed"),
            "{warnings:?}"
        );
        let warnings = warn(
            Stance::NoneFound,
            &[],
            &["good first issue"],
            &["disclose_in_pr"],
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains(
                "stance none_found together with forbidden label `good first issue`, requirement disclose_in_pr"
            ),
            "{warnings:?}"
        );
        assert!(warn(Stance::Bans, &["code=forbidden"], &["gfi"], &[]).is_empty());
        assert!(warn(
            Stance::Restricts,
            &["code=allowed"],
            &[],
            &["disclose_in_pr"]
        )
        .is_empty());
        assert!(warn(Stance::NoneFound, &[], &[], &[]).is_empty());
    }
}
