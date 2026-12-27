//! contrib-scout: a shared notebook for agents scouting open-source work.
//!
//! Agents search GitHub, read repositories' contribution policies and their
//! issues, and record what they concluded as marks. Every later read, by any
//! agent on the machine, comes back with those marks attached, and repeated
//! reads come from one shared cache. Nothing is ever written to GitHub.

mod evidence;
mod gh;
mod github;
mod model;
mod store;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Parser, Subcommand};
use github::policy;
use model::{Repo, Status, Target};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use store::{Mark, Store};

const SEARCH_TTL: Duration = Duration::from_secs(6 * 3600);
/// GitHub exposes only the first 1,000 results of a search.
const SEARCH_WINDOW: u32 = 1000;
const ISSUES_TTL: Duration = Duration::from_secs(30 * 60);
const ISSUE_TTL: Duration = Duration::from_secs(10 * 60);
const POLICY_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Name recorded on the marks you write (required to mark).
    #[arg(long, global = true, env = "CONTRIB_SCOUT_AGENT")]
    agent: Option<String>,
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
    /// Quick summary of a repository's contribution documents (CONTRIBUTING,
    /// AI policy, AGENTS.md, PR template, README, ... also from
    /// OWNER/.github): the lines about AI and contributing, as written.
    Policy {
        repo: Repo,
        /// Return this file whole (repeatable), or list this folder. Takes a
        /// path as printed in the summary, or any other path in the repository.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Search the cached files, or those named with --path, for this
        /// regular expression instead (repeatable; case is ignored).
        #[arg(long)]
        grep: Vec<String>,
        /// Print plain text with line numbers instead of JSON.
        #[arg(long)]
        text: bool,
    },
    /// Recent human maintainer PRs and reviews (30-day sample), changed
    /// paths and the repository's CODEOWNERS file, when available.
    Maintainers { repo: Repo },
    /// Open issues grouped by mark, with historical closed-unmerged PR
    /// counts. Incomplete counts are lower bounds or null when unknown.
    Issues {
        repo: Repo,
        /// Most unmarked issues to print in full (0: all). Mark them and run
        /// again for the next ones: the list comes from the cache.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// One issue in full with its body, comments, marks, linked pull requests,
    /// cross-references, attributed maintainer opinions and up to five
    /// historical PR discussions, reviews and closing events.
    Issue {
        /// owner/repo#123 or an issue URL.
        target: Target,
    },
    /// Mark repositories or issues for every agent. `--status wip` is a
    /// claim: it never takes a target another agent has marked (listed under
    /// `held_by_others`) nor replaces your own final mark (listed under
    /// `already_marked_by_you`).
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
    /// Remove marks. Another agent's live `wip` claim stays (listed under
    /// `held_by_others`) until it expires.
    Unmark {
        #[arg(required = true)]
        targets: Vec<Target>,
    },
    /// List marks, newest first (no request).
    Marks {
        /// Only these targets (owner/repo or owner/repo#123).
        targets: Vec<Target>,
        /// Only this repository and its issues.
        #[arg(long)]
        repo: Option<Repo>,
        /// Only marks written by this agent.
        #[arg(long)]
        by: Option<String>,
        #[arg(long, value_enum)]
        status: Option<Status>,
        /// Only marks carrying this tag.
        #[arg(long)]
        tag: Option<String>,
        /// Most marks to print (0: all); `total` counts every match.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Tags in use, with counts: reuse these before inventing synonyms.
    Tags,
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
    /// Words may start with `-` (GitHub negation, e.g. -label:bug).
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,
    /// Results per page before hiding marks (1-100).
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=100))]
    limit: u32,
    /// Page to fetch within GitHub's first 1,000 results.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    page: u32,
    /// GitHub sort key (repos: stars, forks, updated, help-wanted-issues;
    /// issues: comments, created, updated, reactions).
    #[arg(long)]
    sort: Option<String>,
    /// Hide skipped results and live claims. A skipped issue returns
    /// after an update. Use --page with next_page to keep looking.
    #[arg(long)]
    hide_marked: bool,
}

/// Commands of contrib-scout 0.2 that 0.3 no longer has.
const REMOVED_COMMANDS: &[&str] = &[
    "sync",
    "discover",
    "candidates",
    "gate",
    "claim",
    "track",
    "doctor",
    "quota",
    "config",
    "cache",
    "repo",
];

/// A usage error as the message of the documented `{"error": ...}`: clap's
/// text without colors, the usage lines and the help hint.
fn usage_error(error: &clap::Error) -> String {
    let rendered = error.render().to_string();
    if error.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        // The rendered text is the whole help: keep its usage line.
        let usage = rendered
            .lines()
            .find_map(|line| line.strip_prefix("Usage: "))
            .unwrap_or("contrib-scout <COMMAND>");
        return format!("a subcommand is required: {usage} (add --help to list them)");
    }
    let rendered = rendered.strip_prefix("error: ").unwrap_or(&rendered);
    let mut message = rendered
        .lines()
        .take_while(|line| !line.starts_with("Usage:") && !line.starts_with("For more information"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(ContextValue::String(command)) = error.get(ContextKind::InvalidSubcommand) {
        if REMOVED_COMMANDS.contains(&command.as_str()) {
            message += " (contrib-scout 0.3 replaced the 0.2 commands; run contrib-scout --help)";
        }
    }
    message
}

/// Options that take a value, of `search` and global.
const VALUE_FLAGS: &[&str] = &["--limit", "--page", "--sort", "--agent", "--db"];

/// `search` query words may start with `-` (GitHub's negation,
/// `-label:bug`), which clap would read as flags; and clap's own
/// `allow_hyphen_values` would turn every flag after the query into a query
/// word. So the words go behind a `--`, and the flags (anything else starting
/// with `--`, or `-h`) stay in front, in either order on the command line.
fn escape_search_words(args: Vec<OsString>) -> Vec<OsString> {
    let text = |arg: &OsString| arg.to_string_lossy().into_owned();
    // The first word from `at` on that is not a flag or a flag's value.
    let word_from = |mut at: usize| {
        while let Some(arg) = args.get(at).map(text) {
            if VALUE_FLAGS.contains(&arg.as_str()) {
                at += 2;
            } else if arg.starts_with('-') {
                at += 1;
            } else {
                break;
            }
        }
        at
    };
    let at = word_from(1);
    if args.get(at).map(text).as_deref() != Some("search") {
        return args;
    }
    // `repos` or `issues`; global flags may come before it.
    let kind = word_from(at + 1);
    if kind >= args.len() {
        return args;
    }
    let (head, tail) = args.split_at(kind + 1);
    let (mut flags, mut words) = (Vec::new(), Vec::new());
    let mut tail = tail.iter();
    while let Some(arg) = tail.next() {
        let word = text(arg);
        if word == "--" {
            words.extend(tail.by_ref().cloned());
        } else if VALUE_FLAGS.contains(&word.as_str()) {
            flags.push(arg.clone());
            flags.extend(tail.next().cloned());
        } else if word.starts_with("--") || word == "-h" {
            flags.push(arg.clone());
        } else {
            words.push(arg.clone());
        }
    }
    let mut out = head.to_vec();
    out.extend(flags);
    if !words.is_empty() {
        out.push("--".into());
        out.extend(words);
    }
    out
}

fn parse_cli(args: Vec<OsString>) -> Result<Cli, clap::Error> {
    let cli = Cli::try_parse_from(escape_search_words(args))?;
    if let Command::Search {
        what: SearchKind::Repos(args) | SearchKind::Issues(args),
    } = &cli.command
    {
        let last = SEARCH_WINDOW.div_ceil(args.limit);
        if args.page > last {
            return Err(clap::Error::raw(
                ErrorKind::ValueValidation,
                format!(
                    "--page must be in 1..={last} with --limit {} (GitHub exposes the first {SEARCH_WINDOW} results)",
                    args.limit
                ),
            ));
        }
    }
    Ok(cli)
}

fn main() -> ExitCode {
    let result = match parse_cli(std::env::args_os().collect()) {
        Ok(cli) => run(cli).map_err(|error| (error, ExitCode::FAILURE)),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            error.exit()
        }
        // A command line that could not be read exits 2, as clap itself
        // does: the call was wrong, not the read.
        Err(error) => Err((anyhow::anyhow!(usage_error(&error)), ExitCode::from(2))),
    };
    let (text, code) = match result {
        Ok(Value::String(text)) => (text, ExitCode::SUCCESS),
        Ok(value) => (
            serde_json::to_string_pretty(&value).unwrap_or_default(),
            ExitCode::SUCCESS,
        ),
        Err((error, code)) => (json!({ "error": format!("{error:#}") }).to_string(), code),
    };
    // A reader that stops early (`| head`) is not an error worth a panic.
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{text}").and_then(|()| stdout.flush());
    code
}

fn default_db() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "contrib-scout")
        .ok_or_else(|| anyhow::anyhow!("no home directory; pass --db"))?;
    Ok(dirs.data_dir().join("state.db"))
}

fn run(cli: Cli) -> Result<Value> {
    let path = match cli.db {
        Some(path) => path,
        None => {
            let path = default_db()?;
            // Said once: from the next run on, state.db exists.
            let old = path.with_file_name("contrib-scout.db");
            if !path.exists() && old.exists() {
                eprintln!(
                    "note: {} is a contrib-scout 0.2 database; this version keeps a new notebook in state.db and does not read the old one",
                    old.display()
                );
            }
            path
        }
    };
    let mut store = Store::open(&path)?;
    let gh_program = std::env::var_os("CONTRIB_SCOUT_GH").unwrap_or_else(|| "gh".into());
    let api = gh::Gh::new(gh_program);
    let app = App {
        store: &mut store,
        api: &api,
        refresh: cli.refresh,
    };
    app.dispatch(cli.command, cli.agent.as_deref().unwrap_or_default())
}

struct App<'a> {
    store: &'a mut Store,
    api: &'a dyn gh::Api,
    refresh: bool,
}

/// An update can reopen a conclusion. A claim lasts until it expires.
fn changed_since_final_mark(mark: &Mark, updated_at: Option<&str>) -> bool {
    mark.status != Status::Wip && changed_since(mark, updated_at)
}

/// Words that say nothing about what a tag means.
const GENERIC_TAG_WORDS: &[&str] = &[
    "required", "needed", "needs", "need", "no", "not", "has", "have", "first", "only", "the", "a",
    "to", "is",
];

/// Tags seen for the first time that plausibly repeat an existing tag: same
/// namespace (`ai:`, `issue:`, ...) and a shared word, where words match when
/// equal or sharing a 5-character prefix (`disclosure` ~ `disclose`). Only
/// those get an entry. Advice only; the new tag is still written.
fn tag_hints(tags: &[String], counts: &BTreeMap<String, usize>) -> Vec<Value> {
    let split = |tag: &str| -> (String, Vec<String>) {
        let (namespace, rest) = tag.split_once(':').unwrap_or(("", tag));
        let words = rest
            .split(['-', '_', '.', ':'])
            .filter(|w| !w.is_empty() && !GENERIC_TAG_WORDS.contains(w))
            .map(str::to_owned)
            .collect();
        (namespace.to_owned(), words)
    };
    let same_word = |a: &str, b: &str| {
        a == b || a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count() >= 5
    };
    tags.iter()
        .filter(|tag| !counts.contains_key(*tag))
        .filter_map(|tag| {
            let (namespace, words) = split(tag);
            let mut similar: Vec<(&String, usize)> = counts
                .iter()
                .filter(|(existing, _)| {
                    let (ns, existing_words) = split(existing);
                    ns == namespace
                        && existing_words
                            .iter()
                            .any(|e| words.iter().any(|w| same_word(e, w)))
                })
                .map(|(existing, &count)| (existing, count))
                .collect();
            // The most used first.
            similar.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
            let similar: Vec<&String> = similar.iter().take(5).map(|(t, _)| *t).collect();
            (!similar.is_empty()).then(|| json!({ "tag": tag, "similar": similar }))
        })
        .collect()
}

/// The one "changed since marked" rule: GitHub updated the item after the
/// copy the marking agent read was fetched (after the mark, for marks made
/// before that was recorded).
fn changed_since(mark: &Mark, updated_at: Option<&str>) -> bool {
    let seen = mark.seen_at.unwrap_or(mark.marked_at);
    updated_at
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .is_some_and(|updated| updated.with_timezone(&Utc) > seen)
}

/// Longest note printed in the `marked` part of `issues`.
const MARKED_NOTE_CHARS: usize = 160;

/// `text` cut to `max` characters, with `…` when something was cut.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

fn one_line<'a>(flag: &str, value: &'a str) -> Result<&'a str> {
    if value.chars().any(char::is_control) {
        bail!("{flag} must be one line without control characters");
    }
    Ok(value.trim())
}

/// Each target once, in the order given (`O/R` and its URL are one target).
fn unique(mut targets: Vec<Target>) -> Vec<Target> {
    let mut seen = std::collections::HashSet::new();
    targets.retain(|t| seen.insert(t.clone()));
    targets
}

fn meta(fetched: &store::Fetched) -> Value {
    json!({ "fetched_at": fetched.fetched_at, "cached": fetched.cached })
}

impl App<'_> {
    /// `agent` is the caller's name, empty when none was given.
    fn dispatch(self, command: Command, agent: &str) -> Result<Value> {
        match command {
            Command::Search {
                what: SearchKind::Repos(args),
            } => self.search(args, false),
            Command::Search {
                what: SearchKind::Issues(args),
            } => self.search(args, true),
            Command::Policy {
                repo,
                paths,
                grep,
                text,
            } => self.policy(&repo, &paths, &grep, text),
            Command::Maintainers { repo } => self.maintainers(&repo),
            Command::Issues { repo, limit } => self.issues(&repo, limit),
            Command::Issue { target } => self.issue(&target),
            Command::Mark {
                targets,
                status,
                note,
                tags,
            } => {
                let agent = one_line("--agent", agent)?;
                if agent.is_empty() {
                    bail!("set CONTRIB_SCOUT_AGENT (or --agent) before marking: claims and marks are told apart by agent name");
                }
                let note = one_line("--note", &note)?;
                if matches!(status, Status::Skip | Status::Info) && note.is_empty() {
                    bail!("--note is required for {}: say what you found, so others need not reread it", status.as_str());
                }
                let mut tags = tags
                    .iter()
                    .map(|t| model::normalize_tag(t))
                    .collect::<Result<Vec<_>>>()?;
                tags.sort();
                tags.dedup();
                // Read before writing, so the hint compares against others' tags.
                let hints = tag_hints(&tags, &self.tag_counts()?);
                let claim = status == Status::Wip;
                let outcome =
                    self.store
                        .set_marks(&unique(targets), status, note, &tags, agent, claim)?;
                // One line per field, not per target: a batch of 10 stays short.
                let marked: Vec<&str> = outcome.marked.iter().map(|m| m.target.as_str()).collect();
                let mut out = json!({
                    "marked": marked,
                    "status": status,
                    "note": note,
                    "tags": tags,
                    "agent": agent,
                    "replaced": outcome.replaced,
                    "held_by_others": outcome.held_by_others,
                    "already_marked_by_you": outcome.already_marked_by_you,
                    "took_over_expired": outcome.took_over_expired,
                });
                if !hints.is_empty() {
                    out["new_tags"] = json!(hints);
                }
                Ok(out)
            }
            Command::Unmark { targets } => {
                let outcome = self.store.unmark(&unique(targets), agent.trim())?;
                let unmarked: Vec<&str> =
                    outcome.removed.iter().map(|m| m.target.as_str()).collect();
                Ok(json!({
                    "unmarked": unmarked,
                    "removed": outcome.removed,
                    "held_by_others": outcome.held_by_others,
                }))
            }
            Command::Marks {
                targets,
                repo,
                by,
                status,
                tag,
                limit,
            } => {
                let tag = tag.map(|t| model::normalize_tag(&t)).transpose()?;
                let targets = unique(targets);
                let wanted: Vec<String> = targets.iter().map(Target::to_string).collect();
                let mut marks: Vec<Mark> = self
                    .store
                    .marks(repo.as_ref())?
                    .into_iter()
                    .filter(|m| wanted.is_empty() || wanted.contains(&m.target))
                    .filter(|m| by.as_ref().is_none_or(|b| &m.agent == b))
                    .filter(|m| status.is_none_or(|s| m.status == s))
                    .filter(|m| tag.as_ref().is_none_or(|t| m.tags.contains(t)))
                    .collect();
                // Free targets, whatever the filters: no mark, or an expired claim.
                let now = Utc::now().timestamp();
                let mut unmarked = Vec::new();
                for target in &targets {
                    if self.store.mark(target)?.is_none_or(|m| !m.is_live(now)) {
                        unmarked.push(target.to_string());
                    }
                }
                let total = marks.len();
                if limit > 0 {
                    marks.truncate(limit);
                }
                if wanted.is_empty() {
                    Ok(json!({ "total": total, "marks": marks }))
                } else {
                    Ok(json!({ "total": total, "marks": marks, "unmarked": unmarked }))
                }
            }
            Command::Tags => Ok(json!({ "tags": self.tag_counts()? })),
        }
    }

    /// Every tag in use, with how many marks carry it.
    fn tag_counts(&self) -> Result<BTreeMap<String, usize>> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for mark in self.store.marks(None)? {
            for tag in mark.tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        Ok(counts)
    }

    fn repo_mark(&self, repo: &Repo) -> Result<Option<Mark>> {
        self.store.mark(&Target::Repo(repo.clone()))
    }

    fn search(self, args: SearchArgs, issues: bool) -> Result<Value> {
        let query = args.query.join(" ");
        let sort = args.sort.as_deref();
        let kind = if issues { "issues" } else { "repos" };
        // Keep complete first pages cached by earlier versions.
        let prefix = if args.page == 1 {
            "search".to_owned()
        } else {
            format!("search-page:{}", args.page)
        };
        let key = format!(
            "{prefix}:{kind}:{}:{}:{query}",
            args.limit,
            sort.unwrap_or("")
        );
        let fetched = self.store.fetch_validated(
            &key,
            SEARCH_TTL,
            self.refresh,
            |v| v["incomplete"] != true,
            || {
                if issues {
                    github::search_issues(self.api, &query, args.limit, args.page, sort)
                } else {
                    github::search_repos(self.api, &query, args.limit, args.page, sort)
                }
            },
        )?;
        let mut items = Vec::new();
        let mut hidden = 0;
        let now = Utc::now().timestamp();
        for mut item in fetched.value["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let Ok(repo) = item["repo"].as_str().unwrap_or_default().parse::<Repo>() else {
                continue;
            };
            let repo_mark = self.repo_mark(&repo)?;
            let issue_mark = match item["number"].as_u64() {
                Some(number) if issues => self.store.mark(&Target::Issue(repo.clone(), number))?,
                _ => None,
            };
            // A repository mark is about the project, not its latest push.
            let repo_hides = repo_mark.as_ref().is_some_and(|m| m.hides(now));
            let issue_hides = issue_mark.as_ref().is_some_and(|m| {
                m.hides(now) && !changed_since_final_mark(m, item["updated_at"].as_str())
            });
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
        let mut out = json!({
            "query": query,
            "total": fetched.value["total"],
            "hidden_marked": hidden,
            "items": items,
            "meta": meta(&fetched),
        });
        let end = args.page * args.limit;
        let total = fetched.value["total"].as_u64().unwrap_or_default();
        if hidden > 0 && end < SEARCH_WINDOW && u64::from(end) < total {
            out["next_page"] = json!(args.page + 1);
        }
        // GitHub timed out part of the search: the items are not the whole answer.
        if fetched.value["incomplete"] == json!(true) {
            out["incomplete"] = json!(true);
        }
        Ok(out)
    }

    fn policy(self, repo: &Repo, paths: &[String], grep: &[String], text: bool) -> Result<Value> {
        let search = if grep.is_empty() {
            policy::Search::summary()
        } else {
            policy::Search::grep(grep)?
        };
        let paths = paths
            .iter()
            .map(|path| policy::clean_path(repo, path))
            .collect::<Result<Vec<_>>>()?;
        let fetched = self.store.fetch_with_meta(
            &format!("policy:{}:v3", repo.key()),
            POLICY_TTL,
            self.refresh,
            |_| true,
            || {
                let listing = self.store.fetch(
                    &format!("policy-listing:{repo}"),
                    POLICY_TTL,
                    self.refresh,
                    || policy::read_listing(self.api, repo),
                )?;
                let files = policy::read_files(self.api, repo, &listing.value)?;
                Ok(store::Fetched {
                    cached: listing.cached && files["files"].as_array().is_some_and(Vec::is_empty),
                    fetched_at: listing.fetched_at,
                    value: files,
                })
            },
        )?;
        let known = fetched.value["files"].as_array();
        let known = known.map(Vec::as_slice).unwrap_or_default();
        // A file asked for without a pattern is returned whole.
        let whole = !paths.is_empty() && grep.is_empty();
        let mut files: Vec<Value> = Vec::new();
        let mut meta = meta(&fetched);
        for path in &paths {
            if let Some(file) = known.iter().find(|file| file["path"] == path.as_str()) {
                files.push(file.clone());
                continue;
            }
            let read = self.store.fetch(
                &format!("policy-file:{}:{path}", repo.key()),
                POLICY_TTL,
                self.refresh,
                || policy::read_path(self.api, repo, path),
            )?;
            let mut file = read.value;
            file["fetched_at"] = json!(read.fetched_at);
            if !read.cached {
                meta["cached"] = json!(false);
            }
            files.push(file);
        }
        if paths.is_empty() {
            files = known.to_vec();
        }
        if !whole {
            files = files.iter().map(|file| search.show(file)).collect();
        }

        let mut next = if files.is_empty() {
            "No contribution document was found by name in the places under `searched`. That is not proof there is no policy: check `not_read`, the docs site or `gh`, then mark the repository.".to_owned()
        } else if whole {
            "Mark the repository when you know enough.".to_owned()
        } else {
            "Files with `excerpts` show only the lines around matches of `patterns`. Search the files with --grep, read one whole with --path, or use gh for anything else; then mark the repository.".to_owned()
        };
        if let Some(moved) = fetched.value["moved_to"].as_str() {
            next += &format!(" The repository moved to {moved}: read and mark it under that name.");
        }
        // GitHub's own switches say more than any file when they are off.
        if let Some(fact) = match fetched.value["pull_requests"].as_str() {
            Some("disabled") => Some("pull requests are turned off on GitHub"),
            Some("collaborators_only") => Some("only collaborators can open pull requests"),
            _ => None,
        } {
            next += &format!(" Note: {fact} for this repository; the description and the files say where changes go instead.");
        }

        let mut out = Map::new();
        out.insert("repo".into(), json!(repo));
        out.insert("mark".into(), json!(self.repo_mark(repo)?));
        let mut fields = vec![
            "description",
            "archived",
            "pushed_at",
            "issues_enabled",
            "pull_requests",
            "fork_of",
            "moved_to",
        ];
        if paths.is_empty() {
            fields.extend(["searched", "not_read", "not_read_truncated"]);
        }
        for field in fields {
            if let Some(value) = fetched.value.get(field).filter(|v| !v.is_null()) {
                out.insert(field.into(), value.clone());
            }
        }
        if !whole {
            out.insert("patterns".into(), json!(search.patterns()));
        }
        out.insert("files".into(), json!(files));
        out.insert("next".into(), json!(next));
        out.insert("meta".into(), meta);
        let out = Value::Object(out);
        Ok(if text {
            Value::String(policy::to_text(&out))
        } else {
            out
        })
    }

    fn cache_listing(&self, repo: &Repo, listing: Value) {
        if let Err(error) = self
            .store
            .put(&format!("policy-listing:{repo}"), &listing, Utc::now())
        {
            eprintln!("contrib-scout: could not cache the policy listing for {repo}: {error}");
        }
    }

    fn issues(self, repo: &Repo, limit: usize) -> Result<Value> {
        let fetched = self.store.fetch(
            &format!("issues:{}", repo.key()),
            ISSUES_TTL,
            self.refresh,
            || github::list_issues(self.api, repo, |v| self.cache_listing(repo, v)),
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
        let now = Utc::now().timestamp();
        for mut issue in listed.iter().cloned() {
            let number = issue["number"].as_u64().unwrap_or_default();
            match marks.get(&number) {
                None => unmarked.push(issue),
                // An abandoned claim: free again, shown with the stale mark.
                Some(mark) if !mark.is_live(now) => {
                    issue["mark"] = json!(mark);
                    issue["expired_wip"] = json!(true);
                    unmarked.push(issue);
                }
                Some(mark) if changed_since_final_mark(mark, issue["updated_at"].as_str()) => {
                    issue["mark"] = json!(mark);
                    changed.push(issue);
                }
                Some(mark) => marked.push(json!({
                    "number": number,
                    "title": issue["title"],
                    "status": mark.status,
                    // The whole note is in `marks --repo owner/repo`.
                    "note": clip(&mark.note, MARKED_NOTE_CHARS),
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
        let counts_errors = self.add_counts(repo, &mut unmarked, &mut changed, &mut marked);
        let mut out = json!({
            "repo": repo,
            "repo_mark": self.repo_mark(repo)?,
            "archived": fetched.value["archived"],
            "issues_enabled": fetched.value["issues_enabled"],
            "open_issues": fetched.value["open_issues"],
            "listed": listed.len(),
            // More open issues than were listed: `order` says which were kept.
            "capped": fetched.value["capped"],
            "order": fetched.value["order"],
            "unmarked_total": unmarked_total,
            "unmarked": unmarked,
            "changed_since_marked": changed,
            "marked": marked,
            "meta": meta(&fetched),
        });
        if !counts_errors.is_empty() {
            out["counts_errors"] = json!(counts_errors);
        }
        // The repository was renamed: marks and cache stay under the name asked for.
        if let Some(moved) = fetched.value.get("moved_to") {
            out["moved_to"] = moved.clone();
        }
        Ok(out)
    }

    fn issue(self, target: &Target) -> Result<Value> {
        let Target::Issue(repo, number) = target else {
            bail!("expected owner/repo#number, got {target}");
        };
        let mut fetched = self.store.fetch_validated(
            &format!("issue:{target}"),
            ISSUE_TTL,
            self.refresh,
            |issue| {
                issue["comment_evidence_incomplete"] != true
                    && ["closed_unmerged_prs", "merged_prs", "cross_referenced_prs"]
                        .iter()
                        .all(|field| issue[*field].is_array())
            },
            || github::issue(self.api, repo, *number, |v| self.cache_listing(repo, v)),
        )?;
        self.add_history(&mut fetched.value);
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
