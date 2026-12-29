//! contrib-scout: a mark board shared by the agents scouting open-source
//! work on one machine.
//!
//! What is true on GitHub an agent asks `gh`. What earlier agents concluded
//! is the only thing missing, so that is all this tool keeps: marks on
//! repositories and issues. Its `search` is `gh search` with those marks
//! added to each result. Nothing is ever written to GitHub.

mod gh;
mod mark;
mod marks;
mod model;
mod store;

use anyhow::{anyhow, bail, Context, Result};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use model::{IssueNumber, Repo, Status, Target};
use serde_json::value::{to_raw_value, RawValue};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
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
    /// Use the flags and query words of `gh search`: see `gh search issues --help`.
    /// Before --, this command handles --help, -h, --json, --web, -w and the
    /// two filters below. Use --flag=value for values like these when passing
    /// a new gh flag. Both --label=--help and --label --help work.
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
        override_usage = "contrib-scout mark [OPTIONS] --status <STATUS> <TARGETS>...\n       contrib-scout mark --file <FILE> [--dry-run|--with-written]\n       contrib-scout mark --stdin [--dry-run|--with-written]"
    )]
    Mark {
        /// owner/repo or owner/repo#123 (several allowed).
        #[arg(required_unless_present_any = ["file", "stdin", "dry_run"])]
        targets: Vec<Target>,
        #[arg(long, value_enum, required_unless_present_any = ["file", "stdin", "dry_run"])]
        status: Option<Status>,
        /// Instead, read a UTF-8 JSON array of marks (target, status, optional
        /// note, tags, keep_details, if_unchanged and if_unmarked).
        #[arg(long, group = "batch", conflicts_with_all = ["targets", "status", "note", "tags"])]
        file: Option<PathBuf>,
        /// Read the same UTF-8 JSON array as --file from standard input.
        #[arg(long, group = "batch", conflicts_with_all = ["file", "targets", "status", "note", "tags"])]
        stdin: bool,
        /// Preview a batch from --file or --stdin without writing it.
        #[arg(long, requires = "batch", conflicts_with_all = ["targets", "status", "with_written"])]
        dry_run: bool,
        /// Include the complete marks just committed in written, in target order.
        #[arg(long)]
        with_written: bool,
        /// Change status but keep each target's own note and tags (empty if unmarked).
        #[arg(long, conflicts_with_all = ["file", "stdin", "note", "tags"])]
        keep_details: bool,
        /// Add a tag to each existing mark with --keep-details. Repeatable.
        #[arg(long, value_name = "TAG", requires = "keep_details", conflicts_with_all = ["batch", "if_unmarked", "note", "tags"])]
        add_tag: Vec<String>,
        /// Remove a tag from each existing mark with --keep-details. Repeatable.
        #[arg(long, value_name = "TAG", requires = "keep_details", conflicts_with_all = ["batch", "if_unmarked", "note", "tags"])]
        remove_tag: Vec<String>,
        /// Replace one target only if its mark still matches this complete JSON
        /// object from marks, search or written. Use - to read it from stdin.
        #[arg(long, value_name = "MARK", conflicts_with_all = ["file", "stdin"])]
        if_unchanged: Option<String>,
        /// Mark one target only if it has no mark.
        #[arg(long, conflicts_with_all = ["file", "stdin", "if_unchanged"])]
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
    #[command(
        override_usage = "contrib-scout unmark [OPTIONS] <TARGETS>...\n       contrib-scout unmark --file <FILE>"
    )]
    Unmark {
        #[arg(required_unless_present = "file")]
        targets: Vec<Target>,
        /// Read a nonempty UTF-8 JSON array of complete marks. Remove them
        /// together only if every mark still matches.
        #[arg(long, conflicts_with_all = ["targets", "if_unchanged"])]
        file: Option<PathBuf>,
        /// Remove the mark on one target only if it still matches this complete
        /// JSON object from marks, search or written. Use - to read it from stdin.
        #[arg(long, value_name = "MARK")]
        if_unchanged: Option<String>,
    },
    /// List local marks, newest first by default.
    Marks(marks::Listing),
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
                out["target"] = json!(conflict.target);
            }
            if let Some(location) = error.downcast_ref::<mark::Location>() {
                if let Some(n) = location.entry {
                    out["entry"] = json!(n);
                }
                if let Some(target) = &location.target {
                    out["target"] = json!(target);
                }
            }
            (out.to_string(), code)
        }
    };
    if let Err(error) = write_result(&text) {
        // A reader that stops early (`| head`) leaves the command's status alone.
        if error.kind() != std::io::ErrorKind::BrokenPipe {
            let _ = writeln!(
                std::io::stderr(),
                "contrib-scout: writing to stdout: {error}. Changes may already have committed. Check marks before retrying."
            );
            if code == ExitCode::SUCCESS {
                return ExitCode::FAILURE;
            }
        }
    }
    code
}

fn write_result(text: &str) -> std::io::Result<()> {
    // On Unix, Stdout silently accepts EBADF even for a read-only file.
    #[cfg(unix)]
    let mut stdout = {
        use std::os::fd::AsFd;
        std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?)
    };
    #[cfg(not(unix))]
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", text.trim_end())?;
    stdout.flush()
}

fn default_db() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "contrib-scout")
        .ok_or_else(|| anyhow!("no home directory; pass --db"))?;
    Ok(dirs.data_dir().join("state.db"))
}

/// gh search issues and repos flags that take the next word as a value.
/// Unknown flags still go to gh. For those, use --flag=value when the
/// value would otherwise be a flag of ours.
const VALUE_FLAGS: &[&str] = &[
    "-L",
    "-R",
    "-q",
    "-t",
    "--app",
    "--assignee",
    "--author",
    "--closed",
    "--commenter",
    "--comments",
    "--created",
    "--followers",
    "--forks",
    "--good-first-issues",
    "--help-wanted-issues",
    "--include-forks",
    "--interactions",
    "--involves",
    "--jq",
    "--json",
    "--label",
    "--language",
    "--license",
    "--limit",
    "--match",
    "--mentions",
    "--milestone",
    "--number-topics",
    "--order",
    "--owner",
    "--project",
    "--reactions",
    "--repo",
    "--search-type",
    "--size",
    "--sort",
    "--stars",
    "--state",
    "--team-mentions",
    "--template",
    "--topic",
    "--updated",
    "--visibility",
];

/// Keep each flag with its value and `--` with all the words after it.
/// Only the first argument of each group can be a flag of ours.
fn search_groups(mut args: &[String]) -> impl Iterator<Item = (&str, &[String])> {
    std::iter::from_fn(move || {
        let arg = args.first()?.as_str();
        let len = match arg {
            "--" => args.len(),
            _ if args.len() > 1 && VALUE_FLAGS.contains(&arg) => 2,
            _ => 1,
        };
        let (group, rest) = args.split_at(len);
        args = rest;
        Some((arg, group))
    })
}

/// Runs the command and returns what to print.
fn run(cli: Cli) -> Result<String> {
    if let Command::Search { args, .. } = &cli.command {
        if search_groups(args).any(|(arg, _)| matches!(arg, "--help" | "-h")) {
            let mut command = Cli::command();
            let search = command.find_subcommand_mut("search");
            return Ok(search.expect("search").render_long_help().to_string());
        }
    }
    let path = match cli.db {
        Some(path) => path,
        None => default_db()?,
    };
    let agent = cli.agent.as_deref();
    let explain = |error| store::explain(&path, error);
    match &cli.command {
        Command::Mark {
            file,
            stdin,
            dry_run,
            with_written,
            ..
        } if file.is_some() || *stdin => {
            // Even initializing a new board takes a write lock. Finish reading first.
            let agent = writer(agent)?;
            let entries = mark::read_batch(file.as_deref())?;
            let result = if *dry_run {
                store::preview(&path, &entries, agent).map(|preview| {
                    let mut out = json!({});
                    out["preview"] = Value::Array(preview);
                    out
                })
            } else {
                let requires_mark = entries.iter().any(|(_, change)| change.requires_mark());
                Store::open_for_write(&path, requires_mark)?
                    .set_marks(entries.iter().map(|(t, c)| (t, c)), agent, *with_written)
                    .map(|result| {
                        let marked: Vec<_> = entries.iter().map(|(t, _)| t.to_string()).collect();
                        result.output(marked, agent)
                    })
            }
            .map_err(explain);
            let out = if *stdin {
                result.context("stdin")?
            } else {
                result?
            };
            Ok(serde_json::to_string_pretty(&out)?)
        }
        Command::Unmark {
            file: Some(file), ..
        } => {
            let entries = mark::read_removals(file)?;
            let removed = Store::open_for_write(&path, true)?
                .unmark_batch(&entries)
                .map_err(explain)?;
            let out = json!({ "removed": removed });
            Ok(serde_json::to_string_pretty(&out)?)
        }
        _ => execute(&path, cli.command, agent).map_err(explain),
    }
}

impl store::Write {
    fn output(self, marked: Vec<String>, agent: &str) -> Value {
        let mut out = json!({ "marked": marked, "agent": agent, "replaced": self.replaced });
        if let Some(written) = self.written {
            out["written"] = json!(written);
        }
        out
    }
}

fn writer(agent: Option<&str>) -> Result<&str> {
    let agent = one_line("--agent", agent.unwrap_or_default())?;
    if agent.is_empty() {
        bail!("set CONTRIB_SCOUT_AGENT (or --agent) before marking: a mark says who wrote it");
    }
    Ok(agent)
}

fn execute(path: &Path, command: Command, agent: Option<&str>) -> Result<String> {
    let out = match command {
        Command::Annotate(Annotation::Issues { repo }) => {
            let store = Store::open(path)?;
            let input =
                std::io::read_to_string(std::io::stdin()).context("reading issues from stdin")?;
            let results = annotate_issues(&store, &input, repo.as_ref())?;
            return Ok(serde_json::to_string(&results)?);
        }
        Command::Search { kind, args } => {
            let store = Store::open(path)?;
            let program = std::env::var_os("CONTRIB_SCOUT_GH").unwrap_or_else(|| "gh".into());
            let (results, hidden) = search(&store, kind, &args, |args| gh::run(&program, args))?;
            if hidden > 0 {
                // With both flags, the one that leaves out more.
                let filter = if search_groups(&args).any(|(arg, _)| arg == "--only-unmarked") {
                    "--only-unmarked"
                } else {
                    "--hide-marked"
                };
                let _ = writeln!(
                    std::io::stderr().lock(),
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
            with_written,
            keep_details,
            add_tag,
            remove_tag,
            if_unchanged,
            if_unmarked,
            note,
            tags,
            ..
        } => {
            let agent = writer(agent)?;
            let status = status.expect("clap requires --status for positional targets");
            let mut change = if !add_tag.is_empty() || !remove_tag.is_empty() {
                mark::Change::edit_tags(status, &add_tag, &remove_tag)?
            } else if keep_details {
                mark::Change::keep(status)
            } else {
                mark::Change::new(status, &note, &tags)?
            };
            if if_unmarked {
                change.expected = Some(mark::if_unmarked(&targets)?);
            } else if let Some(input) = if_unchanged {
                change.expected = Some(mark::if_unchanged(input, &targets)?);
            }
            let targets = unique(targets);
            let mut store = Store::open_for_write(path, change.requires_mark())?;
            let result =
                store.set_marks(targets.iter().map(|t| (t, &change)), agent, with_written)?;
            let marked: Vec<String> = targets.iter().map(Target::to_string).collect();
            let mut out = result.output(marked, agent);
            out["status"] = json!(status);
            // Only the ordinary positional form has a shared note and tags.
            if let mark::Details::Replace { note, tags } = change.details {
                out["note"] = json!(note);
                out["tags"] = json!(tags);
            }
            out
        }
        Command::Unmark {
            targets,
            if_unchanged,
            ..
        } => {
            let expected = if_unchanged
                .map(|input| mark::if_unchanged(input, &targets))
                .transpose()?;
            let mut store = Store::open_for_write(path, expected.is_some())?;
            json!({ "removed": store.unmark(&unique(targets), expected.as_ref())? })
        }
        Command::Marks(listing) => listing.run(&Store::open(path)?)?,
        Command::Tags => {
            let store = Store::open(path)?;
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            let snapshot = store.read_snapshot()?;
            for mark in store.marks(None)? {
                for tag in mark.tags {
                    *counts.entry(tag).or_default() += 1;
                }
            }
            snapshot.commit()?;
            json!({ "tags": counts })
        }
    };
    Ok(serde_json::to_string_pretty(&out)?)
}

fn one_line<'a>(flag: &str, value: &'a str) -> Result<&'a str> {
    if value
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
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

/// The true spellings accepted by gh's boolean flags (Go's strconv.ParseBool).
fn opens_browser(arg: &str) -> bool {
    // A short boolean flag may start a group, as in -wL5.
    arg == "--web"
        || (arg.starts_with("-w") && !arg.starts_with("-w="))
        || matches!(
            arg.split_once('='),
            Some(("--web" | "-w", "1" | "t" | "T" | "true" | "True" | "TRUE"))
        )
}

/// `gh search` with the agent's arguments as given, except that the two filters
/// are ours and the fields that name a result are added. Returns the results
/// `gh` printed, in its order, each with its marks, and how many the filter
/// left out.
fn search(
    store: &Store,
    kind: Kind,
    args: &[String],
    gh: impl FnOnce(&[String]) -> Result<Vec<u8>>,
) -> Result<(Vec<Value>, usize)> {
    let mut sent = ["search", kind.as_str(), "--json", kind.default_fields()]
        .map(String::from)
        .to_vec();
    let mut hide = false;
    let mut only_unmarked = false;
    for (arg, group) in search_groups(args) {
        match arg {
            "--" => {
                if let Some(filter) = group
                    .iter()
                    .find(|word| matches!(word.as_str(), "--hide-marked" | "--only-unmarked"))
                {
                    bail!("{filter} goes before `--`: behind it, gh would search for it as a word");
                }
            }
            "--hide-marked" | "--only-unmarked" => {
                hide = true;
                only_unmarked |= arg == "--only-unmarked";
                continue;
            }
            _ if opens_browser(arg) => bail!(
                "contrib-scout cannot open a browser: run `gh search {} ... --web` instead",
                kind.as_str()
            ),
            _ if arg == "--json" || arg.starts_with("--json=") => {
                sent[3] = kind.naming_fields().to_owned();
            }
            _ => {}
        }
        sent.extend_from_slice(group);
    }
    if sent.len() == 4 || sent[4..] == ["--"] {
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
    let text = text.trim().split(['?', '#']).next().unwrap();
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

/// A row can carry gh and REST names together. All supplied names describe the same mark key.
fn check_repository_names(repository: &Fields, repo: &Repo) -> Result<()> {
    let full_name = repo.key();
    for (field, expected) in [
        ("name", &repo.name),
        ("owner", &repo.owner),
        ("fullName", &full_name),
        ("full_name", &full_name),
    ] {
        let Some(value) = repository.get(field) else {
            continue;
        };
        let name: String = if field == "owner" && value.get().starts_with('{') {
            #[derive(serde::Deserialize)]
            struct Owner {
                login: String,
            }
            serde_json::from_str::<Owner>(value.get())
                .context("expected repository.owner.login")?
                .login
        } else {
            serde_json::from_str(value.get())
                .with_context(|| format!("expected a name in repository.{field}"))?
        };
        if !name.eq_ignore_ascii_case(expected) {
            bail!("repository.{field} does not match {repo}");
        }
    }
    Ok(())
}

fn issue_identity(row: &Fields, repo: Option<&Repo>) -> Result<(Repo, IssueNumber)> {
    let number = row
        .get("number")
        .and_then(|n| serde_json::from_str(n.get()).ok())
        .and_then(IssueNumber::new)
        .context("expected a positive integer issue number")?;
    let repository = row
        .get("repository")
        .map(|value| fields(value))
        .transpose()?
        .unwrap_or_default();
    let repo = match repository.get("nameWithOwner") {
        Some(value) => {
            let name: String =
                serde_json::from_str(value.get()).context("expected repository.nameWithOwner")?;
            let named = issue_repo(&name)?;
            if repo.is_some_and(|r| *r != named) {
                bail!("repository.nameWithOwner {name:?} conflicts with --repo");
            }
            check_repository_names(&repository, &named)?;
            named
        }
        None => {
            for field in ["name", "owner", "full_name", "fullName", "html_url"] {
                if repository.contains_key(field) {
                    bail!("repository.{field} requires repository.nameWithOwner");
                }
            }
            repo.context("missing repository.nameWithOwner or --repo")?
                .clone()
        }
    };
    for field in ["url", "html_url"] {
        if let Some(url) = repository.get(field) {
            if checked_url(url)?.parse::<Repo>()? != repo {
                bail!("repository.{field} does not match {repo}");
            }
        }
    }
    for field in ["url", "html_url"] {
        let Some(url) = row.get(field) else { continue };
        let url = checked_url(url)?;
        // Only the URL path identifies the issue. A numeric fragment on a repository
        // page is accepted as CLI target shorthand, but is still a repository link.
        let path = url.split(['?', '#']).next().unwrap();
        if path.parse::<Target>()? != Target::Issue(repo.clone(), number) {
            bail!("{field} does not match {repo}#{}", number.get());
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
