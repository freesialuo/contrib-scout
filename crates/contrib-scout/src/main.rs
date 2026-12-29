//! contrib-scout: a mark board shared by the agents scouting open-source
//! work on one machine.
//!
//! What is true on GitHub an agent asks `gh`. What earlier agents concluded
//! is the only thing missing, so that is all this tool keeps: marks on
//! repositories and issues. Its `search` is `gh search` with those marks
//! added to each result. Nothing is ever written to GitHub.

mod gh;
mod mark;
mod model;
mod store;

use anyhow::{anyhow, bail, Context, Result};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use model::{IssueNumber, Repo, Status, Target};
use serde_json::value::{to_raw_value, RawValue};
use serde_json::{json, Value};
use std::collections::{btree_map::Entry, BTreeMap};
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use store::{Mark, Store};

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Name recorded on the marks you write (required to mark).
    #[arg(long, global = true, env = "CONTRIB_SCOUT_AGENT")]
    agent: Option<String>,
    /// Shared database (default: the user data directory).
    #[arg(long, global = true, env = "CONTRIB_SCOUT_DB")]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add current local marks to a JSON array on stdin, without calling `gh`.
    #[command(subcommand)]
    Annotate(Annotation),
    /// `gh search repos` or `gh search issues`, with the marks on each result.
    ///
    /// Everything after `repos` or `issues` goes to `gh search` unchanged, so
    /// all its flags and query words work: see `gh search issues --help`.
    /// The answer is the JSON array `gh` prints. A repository gets `mark`; an
    /// issue gets `mark` and `repo_mark`; they are null when there is none.
    ///
    /// Without --json the fields are those `gh` shows by default, and `url`.
    /// With --json they are the ones you ask for, and those that name the
    /// result (`fullName`, or `repository` and `number`).
    ///
    /// Two flags are not from `gh`, and say on stderr how many of the results
    /// they left out. --hide-marked leaves out those whose mark, or whose
    /// repository's mark, is `skip`. --only-unmarked does the same, and leaves
    /// out every other result with a mark of its own: an unmarked issue stays
    /// even if its repository has `info`, `shortlist` or `wip`. With both,
    /// --only-unmarked applies.
    ///
    /// --agent and --db go before `search`.
    ///
    /// --jq and --template run inside `gh`, before the marks are added: for
    /// other filters on marks, pipe the output of this command instead.
    #[command(
        override_usage = "contrib-scout search <repos|issues> [--hide-marked] [--only-unmarked] [FLAGS AND WORDS OF gh search]"
    )]
    Search {
        kind: Kind,
        #[arg(last = true, hide = true)]
        args: Vec<String>,
    },
    /// Mark repositories or issues for every agent, over any mark that is
    /// there: the answer lists the marks it replaced. A mark stops no one.
    #[command(
        override_usage = "contrib-scout mark [OPTIONS] --status <STATUS> <TARGETS>...\n       contrib-scout mark --file <FILE>"
    )]
    Mark {
        /// owner/repo or owner/repo#123 (several allowed).
        #[arg(required_unless_present = "file")]
        targets: Vec<Target>,
        #[arg(long, value_enum, required_unless_present = "file")]
        status: Option<Status>,
        /// Instead, read a UTF-8 JSON array of marks (target, status, optional
        /// note, tags and if_unchanged).
        #[arg(long, conflicts_with_all = ["targets", "status", "note", "tags"])]
        file: Option<PathBuf>,
        /// Change status but keep each target's own note and tags (empty if unmarked).
        #[arg(long, conflicts_with_all = ["file", "note", "tags"])]
        keep_details: bool,
        /// Replace one target only if its mark still matches this complete JSON
        /// object from marks or search. Use - to read the object from stdin.
        #[arg(long, value_name = "MARK", conflicts_with = "file")]
        if_unchanged: Option<String>,
        /// Mark one target only if it has no mark.
        #[arg(long, conflicts_with_all = ["file", "if_unchanged"])]
        if_unmarked: bool,
        /// What you found and where, in one line of your own words (required
        /// for skip and info).
        #[arg(long, default_value = "")]
        note: String,
        /// Free-form tags, repeatable: ai:banned, ai:human-review-required,
        /// ai:disclose, pr:not-accepted, issue:assigned, ...
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// Remove marks, anyone's: the answer lists them.
    Unmark {
        #[arg(required = true)]
        targets: Vec<Target>,
        /// Remove the mark on one target only if it still matches this complete
        /// JSON object from marks or search. Use - to read the object from stdin.
        #[arg(long, value_name = "MARK")]
        if_unchanged: Option<String>,
    },
    /// List marks, newest first.
    Marks {
        /// Only these targets (owner/repo or owner/repo#123).
        targets: Vec<Target>,
        /// Add `repo_marks`: the marks on the repositories of the issues listed,
        /// keyed by owner/repo (null if unmarked). With targets, of every issue
        /// named, even one left out by a filter or --limit.
        #[arg(long)]
        with_repo: bool,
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
enum Annotation {
    /// Refresh mark and repo_mark on each issue, keeping order and repeats.
    ///
    /// Read a JSON array from stdin. Each object needs a positive integer
    /// `number` and either `repository.nameWithOwner` or --repo. Issue and
    /// repository URLs must agree with these fields and point to github.com.
    Issues {
        /// Use this owner/repo for every issue.
        #[arg(long, value_parser = issue_repo)]
        repo: Option<Repo>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Repos,
    Issues,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Repos => "repos",
            Self::Issues => "issues",
        }
    }

    /// The fields that name a result. `gh` merges repeated `--json` flags,
    /// so these are added to whatever the agent asked for.
    fn naming_fields(self) -> &'static str {
        match self {
            Self::Repos => "fullName",
            Self::Issues => "repository,number",
        }
    }

    /// The columns `gh` shows when no `--json` is given, and `url`.
    fn default_fields(self) -> &'static str {
        match self {
            Self::Repos => "fullName,description,visibility,updatedAt,url",
            Self::Issues => "repository,number,state,title,labels,updatedAt,url",
        }
    }
}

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
    rendered
        .lines()
        .take_while(|line| !line.starts_with("Usage:") && !line.starts_with("For more information"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What follows `search repos` or `search issues` belongs to `gh`: a `--`
/// put behind the kind keeps clap from reading any of it, including a `--`
/// of the agent's own.
fn fence_search_args(mut args: Vec<OsString>) -> Vec<OsString> {
    let text = |at: usize| args.get(at).and_then(|arg| arg.to_str());
    // The next word that is not --agent, --db or their value.
    let word = |mut at: usize| {
        while let Some(arg) = text(at).filter(|arg| arg.starts_with('-')) {
            at += if matches!(arg, "--agent" | "--db") {
                2
            } else {
                1
            };
        }
        at
    };
    let command = word(1);
    let kind = word(command + 1);
    if text(command) == Some("search") && text(kind).is_some() {
        args.insert(kind + 1, "--".into());
    }
    args
}

fn parse_cli(args: Vec<OsString>) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(fence_search_args(args))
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
        Err(error) => Err((anyhow!(usage_error(&error)), ExitCode::from(2))),
    };
    let (text, code) = match result {
        Ok(text) => (text, ExitCode::SUCCESS),
        Err((error, code)) => {
            let mut out = json!({ "error": format!("{error:#}") });
            if let Some(conflict) = error.downcast_ref::<store::MarkConflict>() {
                out["code"] = json!("mark_conflict");
                out["current"] = json!(conflict.current);
            }
            (out.to_string(), code)
        }
    };
    // A reader that stops early (`| head`) is not an error worth a panic.
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{}", text.trim_end()).and_then(|()| stdout.flush());
    code
}

fn default_db() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "contrib-scout")
        .ok_or_else(|| anyhow!("no home directory; pass --db"))?;
    Ok(dirs.data_dir().join("state.db"))
}

/// The arguments of a search that are flags: those before a `--`.
fn flags(args: &[String]) -> &[String] {
    let end = args.iter().position(|arg| arg == "--");
    &args[..end.unwrap_or(args.len())]
}

/// Runs the command and returns what to print.
fn run(cli: Cli) -> Result<String> {
    if let Command::Search { args, .. } = &cli.command {
        if flags(args).iter().any(|arg| arg == "--help" || arg == "-h") {
            let mut command = Cli::command();
            let search = command.find_subcommand_mut("search");
            return Ok(search.expect("search").render_long_help().to_string());
        }
    }
    let path = match cli.db {
        Some(path) => path,
        None => default_db()?,
    };
    let store = Store::open(&path)?;
    execute(store, cli.command, cli.agent.as_deref()).map_err(|error| store::explain(&path, error))
}

fn execute(mut store: Store, command: Command, agent: Option<&str>) -> Result<String> {
    let out = match command {
        Command::Annotate(Annotation::Issues { repo }) => {
            let input =
                std::io::read_to_string(std::io::stdin()).context("reading issues from stdin")?;
            let results = annotate_issues(&store, &input, repo.as_ref())?;
            return Ok(serde_json::to_string(&results)?);
        }
        Command::Search { kind, args } => {
            let program = std::env::var_os("CONTRIB_SCOUT_GH").unwrap_or_else(|| "gh".into());
            let (results, hidden) = search(&store, kind, &args, |args| gh::run(&program, args))?;
            if hidden > 0 {
                // With both flags, the one that leaves out more.
                let filter = if flags(&args).iter().any(|arg| arg == "--only-unmarked") {
                    "--only-unmarked"
                } else {
                    "--hide-marked"
                };
                eprintln!(
                    "contrib-scout: {filter} left out {hidden} of {} results",
                    hidden + results.len()
                );
            }
            // On one line, as `gh` prints it into a pipe.
            return Ok(Value::Array(results).to_string());
        }
        Command::Mark {
            targets,
            status,
            file,
            keep_details,
            if_unchanged,
            if_unmarked,
            note,
            tags,
        } => {
            let agent = one_line("--agent", agent.unwrap_or_default())?;
            if agent.is_empty() {
                bail!(
                    "set CONTRIB_SCOUT_AGENT (or --agent) before marking: a mark says who wrote it"
                );
            }
            if let Some(path) = file {
                let entries = mark::read_file(&path)?;
                let replaced = store.set_marks(entries.iter().map(|(t, c)| (t, c)), agent)?;
                let marked: Vec<_> = entries.iter().map(|(t, _)| t.to_string()).collect();
                json!({ "marked": marked, "agent": agent, "replaced": replaced })
            } else {
                let status = status.expect("clap requires --status without --file");
                let mut change = if keep_details {
                    mark::Change {
                        status,
                        details: None,
                        expected: None,
                    }
                } else {
                    mark::Change::new(status, &note, &tags)?
                };
                if if_unmarked {
                    change.expected = Some(mark::if_unmarked(&targets)?);
                } else if let Some(input) = if_unchanged {
                    change.expected = Some(mark::if_unchanged(input, &targets)?);
                }
                let targets = unique(targets);
                let replaced = store.set_marks(targets.iter().map(|t| (t, &change)), agent)?;
                let marked: Vec<String> = targets.iter().map(Target::to_string).collect();
                let mut out = json!({
                    "marked": marked,
                    "status": status,
                    "agent": agent,
                    "replaced": replaced,
                });
                // Only the ordinary positional form has a shared note and tags.
                if let Some(details) = change.details {
                    out["note"] = json!(details.note);
                    out["tags"] = json!(details.tags);
                }
                out
            }
        }
        Command::Unmark {
            targets,
            if_unchanged,
        } => {
            let expected = if_unchanged
                .map(|input| mark::if_unchanged(input, &targets))
                .transpose()?;
            json!({ "removed": store.unmark(&unique(targets), expected.as_ref())? })
        }
        Command::Marks {
            targets,
            with_repo,
            repo,
            by,
            status,
            tag,
            limit,
        } => {
            let tag = tag.map(|t| model::normalize_tag(&t)).transpose()?;
            let targets = unique(targets);
            let wanted: Vec<String> = targets.iter().map(Target::to_string).collect();
            let snapshot = store.read_snapshot()?;
            let mut marks: Vec<Mark> = store
                .marks(repo.as_ref())?
                .into_iter()
                .filter(|m| wanted.is_empty() || wanted.contains(&m.target))
                .filter(|m| by.as_ref().is_none_or(|b| &m.agent == b))
                .filter(|m| status.is_none_or(|s| m.status == s))
                .filter(|m| tag.as_ref().is_none_or(|t| m.tags.contains(t)))
                .collect();
            let total = marks.len();
            if limit > 0 {
                marks.truncate(limit);
            }
            let mut out = json!({ "total": total, "marks": marks });
            if !targets.is_empty() {
                // Depends only on the targets, not on the filters.
                let mut unmarked = Vec::new();
                for target in &targets {
                    if store.mark(target)?.is_none() {
                        unmarked.push(target.to_string());
                    }
                }
                out["unmarked"] = json!(unmarked);
            }
            if with_repo {
                // The issues named, marked or not; without targets, those listed.
                let issues: Vec<Target> = if targets.is_empty() {
                    let listed = marks.iter().map(|m| m.target.parse());
                    listed.collect::<Result<_>>()?
                } else {
                    targets
                };
                let mut repo_marks = BTreeMap::new();
                for target in issues {
                    if let Target::Issue(repo, _) = target {
                        if let Entry::Vacant(parent) = repo_marks.entry(repo.key()) {
                            parent.insert(store.mark(&Target::Repo(repo))?);
                        }
                    }
                }
                out["repo_marks"] = json!(repo_marks);
            }
            snapshot.commit()?;
            out
        }
        Command::Tags => {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for mark in store.marks(None)? {
                for tag in mark.tags {
                    *counts.entry(tag).or_default() += 1;
                }
            }
            json!({ "tags": counts })
        }
    };
    Ok(serde_json::to_string_pretty(&out)?)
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

/// The flags of `search` that `gh` does not have.
const FILTERS: [&str; 2] = ["--hide-marked", "--only-unmarked"];

/// `gh search` with the agent's arguments as given, except that `FILTERS`
/// are ours and the fields that name a result are added. Returns the results
/// `gh` printed, in its order, each with its marks, and how many the filter
/// left out.
fn search(
    store: &Store,
    kind: Kind,
    args: &[String],
    gh: impl FnOnce(&[String]) -> Result<Vec<u8>>,
) -> Result<(Vec<Value>, usize)> {
    let flags = flags(args);
    let words = &args[flags.len()..];
    // What cannot work says what to do instead, before gh is asked.
    if flags.iter().any(|arg| arg == "--web" || arg == "-w") {
        bail!(
            "contrib-scout cannot open a browser: run `gh search {} ... --web` instead",
            kind.as_str()
        );
    }
    let ours = |arg: &&String| FILTERS.contains(&arg.as_str());
    if let Some(filter) = words.iter().find(ours) {
        bail!("{filter} goes before `--`: behind it, gh would search for it as a word");
    }
    let fields = if flags
        .iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="))
    {
        kind.naming_fields()
    } else {
        kind.default_fields()
    };
    let mut sent: Vec<String> = ["search", kind.as_str(), "--json", fields]
        .map(String::from)
        .to_vec();
    sent.extend(flags.iter().filter(|arg| !ours(arg)).cloned());
    sent.extend_from_slice(words);
    if sent.len() == 4 {
        // gh refuses a search for nothing, but would take our --json for a flag.
        bail!("specify search keywords or flags");
    }
    let printed = gh(&sent)?;

    let not_results = || {
        anyhow!("gh did not print a list of results that marks can be added to, as happens with some --jq and --template values: leave that flag out and pipe the output of contrib-scout instead")
    };
    let Ok(Value::Array(results)) = serde_json::from_slice(&printed) else {
        return Err(not_results());
    };
    let hide = flags.iter().any(|arg| ours(&arg));
    let only_unmarked = flags.iter().any(|arg| arg == "--only-unmarked");
    let skipped = |mark: &Option<Mark>| mark.as_ref().is_some_and(|m| m.status == Status::Skip);
    let mut shown = Vec::new();
    let mut hidden = 0;
    let snapshot = store.read_snapshot()?;
    for mut result in results {
        let (repo, number) = match kind {
            Kind::Repos => (&result["fullName"], None),
            Kind::Issues => (
                &result["repository"]["nameWithOwner"],
                Some(
                    result["number"]
                        .as_i64()
                        .and_then(IssueNumber::new)
                        .ok_or_else(not_results)?,
                ),
            ),
        };
        let repo: Repo = repo
            .as_str()
            .and_then(|name| name.parse().ok())
            .ok_or_else(not_results)?;
        let (repo_mark, mark) = lookup_marks(store, repo, number)?;
        let own = if number.is_some() { &mark } else { &repo_mark };
        if hide && (skipped(&repo_mark) || skipped(&mark)) || only_unmarked && own.is_some() {
            hidden += 1;
            continue;
        }
        if number.is_some() {
            result["mark"] = json!(mark);
            result["repo_mark"] = json!(repo_mark);
        } else {
            result["mark"] = json!(repo_mark);
        }
        shown.push(result);
    }
    snapshot.commit()?;
    Ok((shown, hidden))
}

/// Both commands read the same pair inside their snapshot, after receiving the input.
fn lookup_marks(
    store: &Store,
    repo: Repo,
    number: Option<IssueNumber>,
) -> Result<(Option<Mark>, Option<Mark>)> {
    let repo_mark = store.mark(&Target::Repo(repo.clone()))?;
    let mark = match number {
        Some(number) => store.mark(&Target::Issue(repo, number))?,
        None => None,
    };
    Ok((repo_mark, mark))
}

fn github_url(text: &str) -> bool {
    let text = text.trim();
    let path = text.split_once("://").map_or(text, |(_, path)| path);
    path.split_once('/').is_some_and(|(host, _)| {
        host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com")
    })
}

fn checked_url(value: &RawValue) -> Result<String> {
    let url: String = serde_json::from_str(value.get()).context("expected a github.com URL")?;
    if !github_url(&url) {
        bail!("expected a github.com URL");
    }
    Ok(url)
}

fn issue_repo(name: &str) -> Result<Repo> {
    if name.contains("://") && !github_url(name) {
        bail!("expected a github.com repository");
    }
    name.parse()
}

type Fields = BTreeMap<String, Box<RawValue>>;

/// Keep caller-supplied values verbatim, including numbers outside f64 precision.
/// A plain map would silently pick the last of two conflicting identity fields.
fn fields(input: &RawValue) -> Result<Fields> {
    struct Object;

    impl<'de> serde::de::Visitor<'de> for Object {
        type Value = Fields;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Fields, M::Error> {
            let mut fields = Fields::new();
            while let Some(name) = map.next_key::<String>()? {
                if fields.contains_key(&name) {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate field {name:?}"
                    )));
                }
                fields.insert(name, map.next_value()?);
            }
            Ok(fields)
        }
    }

    use serde::Deserializer;
    Ok(serde_json::Deserializer::from_str(input.get()).deserialize_map(Object)?)
}

fn issue_identity(row: &Fields, repo: Option<&Repo>) -> Result<(Repo, IssueNumber)> {
    let number = row
        .get("number")
        .and_then(|n| serde_json::from_str(n.get()).ok())
        .and_then(IssueNumber::new)
        .context("expected a positive integer issue number")?;
    let repo = match row.get("repository") {
        Some(repository) => {
            let repository = fields(repository)?;
            let name: String = repository
                .get("nameWithOwner")
                .and_then(|name| serde_json::from_str(name.get()).ok())
                .context("expected repository.nameWithOwner")?;
            let named = issue_repo(&name)?;
            if repo.is_some_and(|r| *r != named) {
                bail!("repository.nameWithOwner {name:?} conflicts with --repo");
            }
            if let Some(url) = repository.get("url") {
                if checked_url(url)?.parse::<Repo>()? != named {
                    bail!("repository.url does not match {named}");
                }
            }
            named
        }
        None => repo
            .context("missing repository.nameWithOwner or --repo")?
            .clone(),
    };
    if let Some(url) = row.get("url") {
        if checked_url(url)?.parse::<Target>()? != Target::Issue(repo.clone(), number) {
            bail!("url does not match {repo}#{}", number.get());
        }
    }
    Ok((repo, number))
}

fn annotate_issues(store: &Store, input: &str, repo: Option<&Repo>) -> Result<Vec<Fields>> {
    let rows: Vec<&RawValue> =
        serde_json::from_str(input.strip_prefix('\u{feff}').unwrap_or(input))
            .context("expected a JSON array of issues on stdin")?;
    let mut results = Vec::with_capacity(rows.len());
    let snapshot = store.read_snapshot()?;
    for (i, raw) in rows.into_iter().enumerate() {
        let context = || format!("row {}", i + 1);
        let mut row = fields(raw).with_context(context)?;
        let (repo, number) = issue_identity(&row, repo).with_context(context)?;
        let (repo_mark, mark) = lookup_marks(store, repo, Some(number))?;
        row.insert("mark".into(), to_raw_value(&mark)?);
        row.insert("repo_mark".into(), to_raw_value(&repo_mark)?);
        results.push(row);
    }
    snapshot.commit()?;
    Ok(results)
}

#[cfg(test)]
mod tests;
