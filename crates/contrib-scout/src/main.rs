//! contrib-scout: a shared notebook for agents scouting open-source work.
//!
//! Agents search GitHub, read repositories' contribution policies and their
//! issues, and record what they concluded as marks. Every later read, by any
//! agent on the machine, comes back with those marks attached, and repeated
//! reads come from one shared cache. Nothing is ever written to GitHub.

mod gh;
mod github;
mod model;
mod store;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use model::{Repo, Status, Target};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use store::{Mark, Store};

const SEARCH_TTL: Duration = Duration::from_secs(6 * 3600);
const ISSUES_TTL: Duration = Duration::from_secs(30 * 60);
const ISSUE_TTL: Duration = Duration::from_secs(10 * 60);
const POLICY_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Name recorded on the marks you write.
    #[arg(
        long,
        global = true,
        env = "CONTRIB_SCOUT_AGENT",
        default_value = "anonymous"
    )]
    agent: String,
    /// Shared database (default: the user data directory).
    #[arg(long, global = true, env = "CONTRIB_SCOUT_DB")]
    db: Option<PathBuf>,
    /// Ask GitHub again even if the cached answer is still fresh.
    #[arg(long, global = true)]
    refresh: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Search GitHub; each result carries its marks.
    Search {
        #[command(subcommand)]
        what: SearchKind,
    },
    /// Read a repository's contribution / AI policy files (CONTRIBUTING,
    /// AI_POLICY, AGENTS.md, PR template, ... also from OWNER/.github).
    Policy { repo: Repo },
    /// A repository's open issues, split into unmarked, changed since
    /// marked, and marked (title and mark only).
    Issues {
        repo: Repo,
        /// Most unmarked issues to print in full (0: all). Mark them and run
        /// again for the next ones: the list comes from the cache.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// One issue in full: body, comments, linked pull requests, marks.
    Issue {
        /// owner/repo#123 or an issue URL.
        target: Target,
    },
    /// Mark repositories or issues for every agent.
    Mark {
        /// owner/repo or owner/repo#123 (several allowed).
        #[arg(required = true)]
        targets: Vec<Target>,
        #[arg(long, value_enum)]
        status: Status,
        /// What you found, in one line (required for skip and info). Others
        /// read it instead of the source, so be precise and cite where.
        #[arg(long, default_value = "")]
        note: String,
        /// Free-form tags, repeatable: ai:banned, ai:human-review-required,
        /// ai:disclose, pr:not-accepted, issue:assigned, ...
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// Remove marks.
    Unmark {
        #[arg(required = true)]
        targets: Vec<Target>,
    },
    /// List marks, newest first (no request).
    Marks {
        /// Only this repository and its issues.
        #[arg(long)]
        repo: Option<Repo>,
        #[arg(long, value_enum)]
        status: Option<Status>,
        /// Only marks carrying this tag.
        #[arg(long)]
        tag: Option<String>,
    },
}

#[derive(Subcommand)]
enum SearchKind {
    /// `gh search repos` syntax, e.g. "language:rust stars:>500".
    Repos(SearchArgs),
    /// `gh search issues` syntax, e.g. "label:\"good first issue\" is:open".
    Issues(SearchArgs),
}

#[derive(clap::Args)]
struct SearchArgs {
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,
    #[arg(long, default_value_t = 30)]
    limit: u32,
    /// GitHub sort key (repos: stars, forks, updated, help-wanted-issues;
    /// issues: comments, created, updated, reactions).
    #[arg(long)]
    sort: Option<String>,
    /// Leave out results marked skip or wip (an issue comes back once it
    /// changed after the mark).
    #[arg(long)]
    hide_marked: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            println!("{}", json!({ "error": format!("{error:#}") }));
            ExitCode::FAILURE
        }
    }
}

fn default_db() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "contrib-scout")
        .ok_or_else(|| anyhow::anyhow!("no home directory; pass --db"))?;
    Ok(dirs.data_dir().join("state.db"))
}

fn run(cli: Cli) -> Result<Value> {
    let path = match cli.db {
        Some(path) => path,
        None => default_db()?,
    };
    let mut store = Store::open(&path)?;
    let gh_program = std::env::var_os("CONTRIB_SCOUT_GH").unwrap_or_else(|| "gh".into());
    let api = gh::Gh::new(gh_program);
    let app = App {
        store: &mut store,
        api: &api,
        refresh: cli.refresh,
    };
    app.dispatch(cli.command, &cli.agent)
}

struct App<'a> {
    store: &'a mut Store,
    api: &'a dyn gh::Api,
    refresh: bool,
}

/// Whether an issue mark still hides its issue: only skip and wip hide, and
/// not once the issue was updated on GitHub after the mark.
fn hides(mark: &Mark, updated_at: Option<&str>) -> bool {
    mark.status.hides() && !changed_since(mark, updated_at)
}

/// The one "changed since marked" rule: GitHub updated the item after the mark.
fn changed_since(mark: &Mark, updated_at: Option<&str>) -> bool {
    updated_at
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .is_some_and(|updated| updated.with_timezone(&Utc) > mark.marked_at)
}

fn meta(fetched: &store::Fetched) -> Value {
    json!({ "fetched_at": fetched.fetched_at, "cached": fetched.cached })
}

impl App<'_> {
    fn dispatch(self, command: Command, agent: &str) -> Result<Value> {
        match command {
            Command::Search {
                what: SearchKind::Repos(args),
            } => self.search(args, false),
            Command::Search {
                what: SearchKind::Issues(args),
            } => self.search(args, true),
            Command::Policy { repo } => self.policy(&repo),
            Command::Issues { repo, limit } => self.issues(&repo, limit),
            Command::Issue { target } => self.issue(&target),
            Command::Mark {
                targets,
                status,
                note,
                tags,
            } => {
                let note = note.trim();
                if note.contains(['\n', '\r']) {
                    bail!("--note must be one line");
                }
                if matches!(status, Status::Skip | Status::Info) && note.is_empty() {
                    bail!("--note is required for {}: say what you found, so others need not reread it", status.as_str());
                }
                let mut tags = tags
                    .iter()
                    .map(|t| model::normalize_tag(t))
                    .collect::<Result<Vec<_>>>()?;
                tags.sort();
                tags.dedup();
                Ok(json!({ "marked": self.store.set_marks(&targets, status, note, &tags, agent)? }))
            }
            Command::Unmark { targets } => Ok(json!({ "unmarked": self.store.unmark(&targets)? })),
            Command::Marks { repo, status, tag } => {
                let tag = tag.map(|t| model::normalize_tag(&t)).transpose()?;
                let marks: Vec<Mark> = self
                    .store
                    .marks(repo.as_ref())?
                    .into_iter()
                    .filter(|m| status.is_none_or(|s| m.status == s))
                    .filter(|m| tag.as_ref().is_none_or(|t| m.tags.contains(t)))
                    .collect();
                Ok(json!({ "marks": marks }))
            }
        }
    }

    fn repo_mark(&self, repo: &Repo) -> Result<Option<Mark>> {
        self.store.mark(&Target::Repo(repo.clone()))
    }

    fn search(self, args: SearchArgs, issues: bool) -> Result<Value> {
        let query = args.query.join(" ");
        let sort = args.sort.as_deref();
        let kind = if issues { "issues" } else { "repos" };
        let key = format!(
            "search:{kind}:{}:{}:{query}",
            args.limit,
            sort.unwrap_or("")
        );
        let fetched = self.store.fetch(&key, SEARCH_TTL, self.refresh, || {
            if issues {
                github::search_issues(self.api, &query, args.limit, sort)
            } else {
                github::search_repos(self.api, &query, args.limit, sort)
            }
        })?;
        let mut items = Vec::new();
        let mut hidden = 0;
        for mut item in fetched.value["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let Ok(repo) = item["repo"].as_str().unwrap_or_default().parse::<Repo>() else {
                continue;
            };
            let updated = item["updated_at"]
                .as_str()
                .or(item["pushed_at"].as_str())
                .map(str::to_owned);
            let repo_mark = self.repo_mark(&repo)?;
            let issue_mark = match item["number"].as_u64() {
                Some(number) if issues => self.store.mark(&Target::Issue(repo.clone(), number))?,
                _ => None,
            };
            // A repository mark is about the project, not its latest push.
            let repo_hides = repo_mark.as_ref().is_some_and(|m| m.status.hides());
            let issue_hides = issue_mark
                .as_ref()
                .is_some_and(|m| hides(m, updated.as_deref()));
            if args.hide_marked && (repo_hides || issue_hides) {
                hidden += 1;
                continue;
            }
            if issues {
                item["repo_mark"] = json!(repo_mark);
                item["mark"] = json!(issue_mark);
            } else {
                item["mark"] = json!(repo_mark);
            }
            items.push(item);
        }
        Ok(json!({
            "query": query,
            "total": fetched.value["total"],
            "hidden_marked": hidden,
            "items": items,
            "meta": meta(&fetched),
        }))
    }

    fn policy(self, repo: &Repo) -> Result<Value> {
        let fetched = self.store.fetch(
            &format!("policy:{}", repo.key()),
            POLICY_TTL,
            self.refresh,
            || github::policy_files(self.api, repo),
        )?;
        let mut out = Map::new();
        out.insert("repo".into(), json!(repo));
        out.insert("mark".into(), json!(self.repo_mark(repo)?));
        out.insert("archived".into(), fetched.value["archived"].clone());
        out.insert("files".into(), fetched.value["files"].clone());
        out.insert(
            "next".into(),
            json!("Read the files; if the project rejects PRs or AI-assisted PRs, `mark <repo> --status skip --note <why>`"),
        );
        out.insert("meta".into(), meta(&fetched));
        Ok(Value::Object(out))
    }

    fn issues(self, repo: &Repo, limit: usize) -> Result<Value> {
        let fetched = self.store.fetch(
            &format!("issues:{}", repo.key()),
            ISSUES_TTL,
            self.refresh,
            || github::list_issues(self.api, repo),
        )?;
        let marks: BTreeMap<u64, Mark> = self
            .store
            .marks(Some(repo))?
            .into_iter()
            .filter_map(|mark| {
                let number = mark.target.split_once('#')?.1.parse().ok()?;
                Some((number, mark))
            })
            .collect();
        let listed = fetched.value["issues"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let (mut unmarked, mut changed, mut marked) = (Vec::new(), Vec::new(), Vec::new());
        for mut issue in listed.iter().cloned() {
            let number = issue["number"].as_u64().unwrap_or_default();
            match marks.get(&number) {
                None => unmarked.push(issue),
                Some(mark) if changed_since(mark, issue["updated_at"].as_str()) => {
                    issue["mark"] = json!(mark);
                    changed.push(issue);
                }
                Some(mark) => marked.push(json!({
                    "number": number,
                    "title": issue["title"],
                    "status": mark.status,
                    "note": mark.note,
                    "tags": mark.tags,
                    "agent": mark.agent,
                    "marked_at": mark.marked_at,
                })),
            }
        }
        let unmarked_total = unmarked.len();
        if limit > 0 {
            unmarked.truncate(limit);
        }
        Ok(json!({
            "repo": repo,
            "repo_mark": self.repo_mark(repo)?,
            "archived": fetched.value["archived"],
            "open_issues": fetched.value["open_issues"],
            "listed": listed.len(),
            "unmarked_total": unmarked_total,
            "unmarked": unmarked,
            "changed_since_marked": changed,
            "marked": marked,
            "meta": meta(&fetched),
        }))
    }

    fn issue(self, target: &Target) -> Result<Value> {
        let Target::Issue(repo, number) = target else {
            bail!("expected owner/repo#number, got {target}");
        };
        let fetched =
            self.store
                .fetch(&format!("issue:{target}"), ISSUE_TTL, self.refresh, || {
                    github::issue(self.api, repo, *number)
                })?;
        let mark = self.store.mark(target)?;
        let changed = mark
            .as_ref()
            .map(|m| changed_since(m, fetched.value["updated_at"].as_str()));
        Ok(json!({
            "repo_mark": self.repo_mark(repo)?,
            "mark": mark,
            "changed_since_marked": changed,
            "issue": fetched.value,
            "meta": meta(&fetched),
        }))
    }
}

#[cfg(test)]
mod tests;
