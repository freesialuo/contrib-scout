//! Contribution documents: found by file name, kept as written, and shown
//! as the lines that match a search.
//!
//! Nothing here reads the structure of a document. Headings, sections and
//! links differ in every repository; the words people write do not.

use super::moved_to;
use crate::gh::{Api, GraphqlError};
use crate::model::Repo;
use anyhow::{bail, Context, Result};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

/// Where GitHub and contributors look, in the repository and in the owner's
/// `.github` repository (whose files apply to every repository of the owner).
const DIRS: &[(&str, &str)] = &[
    ("root", ""),
    ("github", ".github"),
    ("templates", ".github/PULL_REQUEST_TEMPLATE"),
    ("docs", "docs"),
];

/// Paths of the files read, the most important first: how to contribute,
/// what AI agents are told, the README. [`EXTENSION`] follows each.
const FILES: &[&str] = &[
    r"(contribut(e|ing|ion|or[-_]guid)|pull[-_]request[-_]template/?)[^/.]*",
    r"((^|[/_-])(ai|genai|llms?|agents?)[-_](policy|policies|guidelines?|usage|disclosure)|^(\.github/)?(agents|claude|gemini|copilot-instructions))[^/.]*",
    r"^(\.github/|docs/)?readme",
];
const README: usize = 2;
const EXTENSION: &str = r"(\.(md|markdown|mdx|rst|txt|adoc|asciidoc|org))?$";

/// Other documents, named under `not_read` when they are not in `docs/`.
const OTHERS: &str = r"\.(md|markdown|mdx|rst|txt|adoc|asciidoc|org)$";

/// Files read per answer. The rest are named under `not_read`.
const MAX_FILES: usize = 12;

/// Unread files and folders named per answer.
const MAX_NOT_READ: usize = 40;

/// Text kept of one file.
const TEXT_CHARS: usize = 100_000;

/// Text shown of one file in the summary (a file that fits is shown whole)
/// and in the answer to a search of the agent's own.
const SUMMARY_CHARS: usize = 3_000;
const GREP_CHARS: usize = 10_000;

/// Lines shown around a match, and characters shown of one line.
const CONTEXT: usize = 2;
const LINE_CHARS: usize = 500;

/// What the summary looks for, most important first. The word boundaries
/// are ASCII, so that `AI` is found between Chinese characters.
const SUMMARY_PATTERNS: &[&str] = &[
    r"(?-u:\b)(AI|LLMs?|GPT|ChatGPT|Copilot|Claude|Gemini|GenAI|generative|agentic)(?-u:\b)|人工智能|大模型|生成式",
    r"(?-u:\b)(contribut\w*|pull[- ]requests?|PRs?|patch(es)?|CLA|DCO|sign(ed)?-?off(-by)?|good first issues?)(?-u:\b)|贡献|合并请求",
];

/// Git's file mode of a symbolic link (`120000` in octal).
const SYMLINK_MODE: u64 = 0o120_000;

// --- paths

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `path` without empty and `.` segments, with `..` applied (never above
/// the root).
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// What the paths of files in `owner/.github` start with in every answer,
/// and in a `--path` that names one.
fn org_prefix(repo: &Repo) -> String {
    format!("{}/.github:", repo.owner)
}

/// A file's path as printed: `--path` takes it back unchanged.
fn shown(repo: &Repo, org: bool, path: &str) -> String {
    if org {
        org_prefix(repo) + path
    } else {
        path.to_owned()
    }
}

/// Whether a printed path is in `owner/.github`, and its path there.
fn split_shown(repo: &Repo, path: &str) -> (bool, String) {
    let prefix = org_prefix(repo);
    match path.get(..prefix.len()) {
        Some(start) if start.eq_ignore_ascii_case(&prefix) => {
            (true, normalize(&path[prefix.len()..]))
        }
        _ => (false, normalize(path)),
    }
}

/// A `--path` argument as printed in answers.
pub fn clean_path(repo: &Repo, path: &str) -> Result<String> {
    if path.contains("://") {
        bail!("--path takes a path in {repo}, such as docs/contributing.md, not a URL: {path}");
    }
    let (org, path) = split_shown(repo, path);
    Ok(shown(repo, org, &path))
}

// --- reading

fn entries(tree: &Value) -> impl Iterator<Item = &Value> {
    tree["entries"].as_array().into_iter().flatten()
}

/// One request for `HEAD:{path}` of each (in `owner/.github`, path): a
/// file's text or a folder's entries, null when missing. Any error fails the
/// whole read, since caching the rest would hide a file for a day.
fn read_objects(
    api: &dyn Api,
    repo: &Repo,
    paths: &[(bool, String)],
    what: &str,
) -> Result<Vec<Value>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<String> = paths
        .iter()
        .enumerate()
        .map(|(i, (org, path))| {
            format!(
                "f{i}: repository(owner: $owner, name: {}) {{ object(expression: {}) {{ ... on Blob {{ text byteSize isBinary isTruncated }} ... on Tree {{ entries {{ name type mode }} }} }} }}",
                json!(if *org { ".github" } else { repo.name.as_str() }),
                json!(format!("HEAD:{path}")),
            )
        })
        .collect();
    let query = format!("query($owner: String!) {{ {} }}", parts.join("\n"));
    let (data, errors) = api.graphql(&query, &json!({ "owner": repo.owner }))?;
    if let Some(error) = errors.first() {
        bail!("{repo}: {what} failed: {}", error.message);
    }
    Ok((0..paths.len())
        .map(|i| data[format!("f{i}")]["object"].clone())
        .collect())
}

fn is_symlink(entry: &Value) -> bool {
    entry["mode"].as_u64() == Some(SYMLINK_MODE)
}

/// What is kept of a file: its text as written, or why there is none.
fn file(repo: &Repo, org: bool, path: &str, object: &Value, symlink: bool) -> Value {
    let mut out = json!({ "path": shown(repo, org, path) });
    if object.is_null() {
        out["missing"] = json!(true);
    } else if object["entries"].is_array() {
        out["is_directory"] = json!(true);
        out["entries"] = entries(object)
            .filter_map(|e| {
                let name = e["name"].as_str()?;
                let slash = if e["type"] == "tree" { "/" } else { "" };
                Some(json!(shown(repo, org, &join(path, name)) + slash))
            })
            .collect();
    } else {
        out["bytes"] = object["byteSize"].clone();
        match object["text"].as_str() {
            _ if object["isBinary"] == json!(true) => out["binary"] = json!(true),
            None => out["unreadable"] = json!(true),
            // A link's text is its target.
            Some(target) if symlink => {
                let target = normalize(&join(parent(path), target.trim()));
                out["symlink_to"] = json!(shown(repo, org, &target));
            }
            Some(full) => {
                // Nothing is added at the cut: a search must not find it.
                let cut = full.char_indices().nth(TEXT_CHARS).map(|(at, _)| {
                    // After a whole line, so that no line looks shorter than it is.
                    full[..at].rfind('\n').map_or(at, |end| end + 1)
                });
                out["text"] = json!(&full[..cut.unwrap_or(full.len())]);
                if cut.is_some() || object["isTruncated"] == json!(true) {
                    out["truncated"] = json!(true);
                }
            }
        }
    }
    out
}

/// One file or folder that [`read_files`] did not include.
pub fn read_path(api: &dyn Api, repo: &Repo, path: &str) -> Result<Value> {
    let (org, path) = split_shown(repo, path);
    // A file does not say that it is a symbolic link; its folder does.
    let wanted = [(org, path.clone()), (org, parent(&path).to_owned())];
    let objects = read_objects(api, repo, &wanted, "reading --path")?;
    let name = path.rsplit('/').next().unwrap_or_default();
    let symlink = entries(&objects[1]).any(|e| e["name"] == name && is_symlink(e));
    Ok(file(repo, org, &path, &objects[0], symlink))
}

fn file_names() -> Result<Vec<Regex>> {
    let names = FILES.iter();
    names
        .map(|name| compile(&format!("{name}{EXTENSION}")))
        .collect()
}

/// A file to read: its place in [`FILES`], in `owner/.github`, path, symbolic link.
type Wanted = (usize, bool, String, bool);

/// Top-level aliases keep listing errors separate from errors on an issue
/// when both are requested together.
pub(super) fn listing_fields(repo: &Repo) -> String {
    let trees: String = DIRS
        .iter()
        .map(|(alias, dir)| {
            format!(
                "{alias}: object(expression: {}) {{ ... on Tree {{ entries {{ name type mode }} }} }}\n",
                json!(format!("HEAD:{dir}"))
            )
        })
        .collect();
    // The repository may itself be the owner's `.github`.
    let org = if repo.name.eq_ignore_ascii_case(".github") {
        String::new()
    } else {
        format!("org: repository(owner: $owner, name: \".github\") {{ {trees} }}")
    };
    format!(
        "listing: repository(owner: $owner, name: $name) {{ nameWithOwner description isArchived pushedAt hasIssuesEnabled hasPullRequestsEnabled pullRequestCreationPolicy isFork parent {{ nameWithOwner }} {trees} }}
         {org}"
    )
}

/// Fetch the listing alone when no issue request supplied it.
pub fn read_listing(api: &dyn Api, repo: &Repo) -> Result<Value> {
    let query = format!(
        "query($owner: String!, $name: String!) {{ {} }}",
        listing_fields(repo)
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name });
    let (data, errors) = api.graphql(&query, &variables)?;
    listing(repo, &data, &errors)
}

/// Keep just the listing, even when the response also contains an issue.
pub(super) fn listing(repo: &Repo, data: &Value, errors: &[GraphqlError]) -> Result<Value> {
    // Only a missing `owner/.github` is expected. Any other error would turn
    // a failed read into an incomplete answer cached for everyone.
    for error in errors {
        if error.field.as_deref() == Some("org")
            && error.kind.as_deref() == Some("NOT_FOUND")
            && data["org"].is_null()
        {
            continue;
        }
        bail!(
            "{repo}: listing policy directories failed: {}",
            error.message
        );
    }
    if data["listing"].is_null() {
        bail!("{repo}: not found");
    }
    Ok(json!({ "listing": data["listing"], "org": data["org"] }))
}

/// Pick the documents from a fresh or cached listing and read them together.
pub fn read_files(api: &dyn Api, repo: &Repo, data: &Value) -> Result<Value> {
    let meta = &data["listing"];
    let moved = moved_to(&meta["nameWithOwner"], repo);
    // After a transfer, `org` is the old owner's: its rules do not apply.
    let same_owner = moved
        .as_deref()
        .and_then(|name| name.split('/').next())
        .is_none_or(|owner| owner.eq_ignore_ascii_case(&repo.owner));
    let with_org = !repo.name.eq_ignore_ascii_case(".github") && same_owner;

    let names = file_names()?;
    let document = compile(OTHERS)?;
    let mut wanted: Vec<Wanted> = Vec::new();
    let mut others: Vec<String> = Vec::new();
    for (org, source) in [(false, "listing"), (true, "org")] {
        if org && !with_org {
            continue;
        }
        for (alias, dir) in DIRS {
            for entry in entries(&data[source][alias]) {
                let path = join(dir, entry["name"].as_str().unwrap_or_default());
                let folder = entry["type"] == "tree";
                match names.iter().position(|name| name.is_match(&path)) {
                    // It describes `owner/.github`, not this repository.
                    Some(README) if org => {}
                    Some(rank) if !folder => wanted.push((rank, org, path, is_symlink(entry))),
                    Some(_) if !DIRS.iter().any(|(_, listed)| *listed == path) => {
                        others.push(shown(repo, org, &path) + "/");
                    }
                    None if !folder && *dir != "docs" && document.is_match(&path) => {
                        others.push(shown(repo, org, &path));
                    }
                    _ => {}
                }
            }
        }
    }
    wanted.sort_unstable();
    let rest = wanted.split_off(MAX_FILES.min(wanted.len()));
    let rest = rest.iter().map(|(_, org, path, _)| shown(repo, *org, path));
    let mut not_read: Vec<String> = rest.chain(others).collect();
    let not_read_truncated = not_read.len() > MAX_NOT_READ;
    not_read.truncate(MAX_NOT_READ);

    let paths: Vec<(bool, String)> = wanted
        .iter()
        .map(|(_, org, path, _)| (*org, path.clone()))
        .collect();
    let objects = read_objects(api, repo, &paths, "reading policy files")?;
    let files: Vec<Value> = wanted
        .iter()
        .zip(&objects)
        .map(|((_, org, path, symlink), object)| file(repo, *org, path, object, *symlink))
        .collect();

    let mut searched = format!(
        "file names in {}: /, .github/, .github/PULL_REQUEST_TEMPLATE/, docs/",
        repo.key()
    );
    if with_org {
        searched += &format!("; {}/.github: the same", repo.owner);
    }
    // GitHub's own switches: a mirror that takes patches elsewhere has them off.
    let pull_requests = if meta["hasPullRequestsEnabled"] == json!(false) {
        "disabled"
    } else if meta["pullRequestCreationPolicy"] == "COLLABORATORS_ONLY" {
        "collaborators_only"
    } else {
        "enabled"
    };
    let fork_of = (meta["isFork"] == json!(true))
        .then(|| meta["parent"]["nameWithOwner"].as_str())
        .flatten()
        .map(str::to_ascii_lowercase);
    Ok(json!({
        "description": meta["description"],
        "archived": meta["isArchived"],
        "pushed_at": meta["pushedAt"],
        "issues_enabled": meta["hasIssuesEnabled"],
        "pull_requests": pull_requests,
        "fork_of": fork_of,
        "moved_to": moved,
        "searched": searched,
        "files": files,
        "not_read": not_read,
        "not_read_truncated": not_read_truncated,
    }))
}

// --- searching

/// What to look for in the files, and how much to show of each.
pub struct Search {
    patterns: Vec<Regex>,
    budget: usize,
    /// Show a file that fits the budget whole.
    whole: bool,
}

impl Search {
    /// The quick summary: lines about AI, then lines about contributing.
    pub fn summary() -> Self {
        let patterns = SUMMARY_PATTERNS.iter().map(|p| compile(p));
        Self {
            patterns: patterns.collect::<Result<_>>().expect("valid patterns"),
            budget: SUMMARY_CHARS,
            whole: true,
        }
    }

    pub fn grep(patterns: &[String]) -> Result<Self> {
        Ok(Self {
            patterns: patterns.iter().map(|p| compile(p)).collect::<Result<_>>()?,
            budget: GREP_CHARS,
            whole: false,
        })
    }

    pub fn patterns(&self) -> Vec<&str> {
        self.patterns.iter().map(Regex::as_str).collect()
    }

    /// `file` with its matching lines, and the lines around them, in place
    /// of its text. `matches` counts the matching lines, `shown` those in the
    /// answer.
    pub fn show(&self, file: &Value) -> Value {
        let Some(text) = file["text"].as_str() else {
            return file.clone();
        };
        let lines: Vec<&str> = text.lines().collect();
        // (pattern, line, where in the line), the most important first.
        let mut matches: Vec<(usize, usize, usize)> = lines
            .iter()
            .enumerate()
            .filter_map(|(at, line)| {
                let mut found = self.patterns.iter().enumerate();
                found.find_map(|(p, regex)| Some((p, at, regex.find(line)?.start())))
            })
            .collect();
        matches.sort_unstable();
        let mut out = file.clone();
        out["lines"] = json!(lines.len());
        out["matches"] = json!(matches.len());
        if self.whole && text.chars().count() <= self.budget {
            out["shown"] = json!(matches.len());
            return out;
        }
        let starts: HashMap<usize, usize> = matches.iter().map(|m| (m.1, m.2)).collect();
        let mut kept: BTreeMap<usize, String> = BTreeMap::new();
        let mut left = self.budget;
        for (_, at, _) in &matches {
            let around = at.saturating_sub(CONTEXT)..=(at + CONTEXT).min(lines.len() - 1);
            // With the lines around it, or alone when only that fits.
            for range in [around, *at..=*at] {
                let new: Vec<(usize, String)> = range
                    .filter(|i| !kept.contains_key(i))
                    .map(|i| (i, clip(lines[i], starts.get(&i).copied().unwrap_or(0))))
                    .collect();
                let cost: usize = new.iter().map(|(_, line)| line.chars().count() + 1).sum();
                if cost <= left {
                    left -= cost;
                    kept.extend(new);
                    break;
                }
            }
        }
        out["shown"] = json!(matches.iter().filter(|m| kept.contains_key(&m.1)).count());
        let mut excerpts: Vec<(usize, Vec<String>)> = Vec::new();
        for (at, line) in kept {
            match excerpts.last_mut() {
                Some((start, block)) if *start + block.len() == at => block.push(line),
                _ => excerpts.push((at, vec![line])),
            }
        }
        out["excerpts"] = excerpts
            .into_iter()
            .map(|(start, block)| json!({ "line": start + 1, "text": block.join("\n") }))
            .collect();
        if let Some(fields) = out.as_object_mut() {
            fields.remove("text");
        }
        out
    }
}

fn compile(pattern: &str) -> Result<Regex> {
    if pattern.is_empty() {
        bail!("--grep needs a pattern");
    }
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .with_context(|| format!("--grep {pattern}"))
}

/// A line of at most [`LINE_CHARS`], cut around the byte offset `at`; `…`
/// marks each cut.
fn clip(line: &str, at: usize) -> String {
    let length = line.chars().count();
    if length <= LINE_CHARS {
        return line.to_owned();
    }
    let start = line[..at]
        .chars()
        .count()
        .saturating_sub(LINE_CHARS / 2)
        .min(length - LINE_CHARS);
    let middle: String = line.chars().skip(start).take(LINE_CHARS).collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if start + LINE_CHARS < length {
        "…"
    } else {
        ""
    };
    format!("{before}{middle}{after}")
}

// --- plain text

/// Text from GitHub or another agent on one line, safe for a terminal.
fn clean(text: &str) -> String {
    text.replace(|c: char| c.is_control() && c != '\t', "�")
}

/// Lines with their numbers, so that no line of a file can pass for a
/// header of this output.
fn numbered<'a>(start: u64, lines: impl Iterator<Item = &'a str>) -> String {
    lines
        .zip(start..)
        .map(|(line, number)| format!("{number:>5}: {}\n", clean(line)))
        .collect()
}

/// The JSON answer of `policy` as plain text.
pub fn to_text(out: &Value) -> String {
    let field = |name: &str| out[name].as_str().map(clean).filter(|s| !s.is_empty());
    let list = |value: &Value| -> Vec<String> {
        let items = value.as_array().into_iter().flatten();
        items.filter_map(Value::as_str).map(clean).collect()
    };
    let mut text = format!(
        "# {}\narchived: {}, pushed_at: {}\n",
        field("repo").unwrap_or_default(),
        out["archived"],
        field("pushed_at").unwrap_or_else(|| "unknown".to_owned())
    );
    for (name, label) in [
        ("description", "description"),
        ("fork_of", "fork of"),
        ("moved_to", "moved to"),
        ("pull_requests", "pull requests on GitHub"),
    ] {
        if let Some(value) = field(name) {
            text += &format!("{label}: {value}\n");
        }
    }
    if out["issues_enabled"] == json!(false) {
        text += "issues are turned off on GitHub\n";
    }
    let meta = &out["meta"];
    text += &format!(
        "fetched: {}{}\n",
        meta["fetched_at"].as_str().unwrap_or_default(),
        if meta["cached"] == json!(true) {
            " (from the shared cache; --refresh asks GitHub again)"
        } else {
            ""
        }
    );
    let mark = &out["mark"];
    if mark.is_object() {
        let word = |name: &str| clean(mark[name].as_str().unwrap_or_default());
        text += &format!(
            "mark: {}{} by {} [{}] {}\n",
            word("status"),
            if mark["expired"] == json!(true) {
                " (expired)"
            } else {
                ""
            },
            word("agent"),
            list(&mark["tags"]).join(", "),
            word("note")
        );
    }
    if let Some(searched) = field("searched") {
        text += &format!("searched: {searched}\n");
    }
    for pattern in list(&out["patterns"]) {
        text += &format!("pattern: {pattern}\n");
    }
    for file in out["files"].as_array().into_iter().flatten() {
        text += &format!(
            "\n==> {} <==",
            clean(file["path"].as_str().unwrap_or_default())
        );
        if let (Some(lines), Some(matches), Some(shown)) = (
            file["lines"].as_u64(),
            file["matches"].as_u64(),
            file["shown"].as_u64(),
        ) {
            text += &format!(" {lines} lines, {shown} of {matches} matches shown");
        }
        if file["truncated"] == json!(true) {
            text += " (truncated)";
        }
        if let Some(at) = file["fetched_at"].as_str() {
            text += &format!(" (fetched {at})");
        }
        text += "\n";
        if let Some(target) = file["symlink_to"].as_str() {
            text += &format!("(symbolic link to {})\n", clean(target));
        } else if file["is_directory"] == json!(true) {
            text += &format!("(directory) {}\n", list(&file["entries"]).join("  "));
        } else if let Some(whole) = file["text"].as_str() {
            text += &numbered(1, whole.lines());
        }
        for (flag, words) in [
            ("missing", "(missing)\n"),
            ("binary", "(binary file)\n"),
            ("unreadable", "(GitHub returned no text for this file)\n"),
        ] {
            if file[flag] == json!(true) {
                text += words;
            }
        }
        let blocks: Vec<String> = file["excerpts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| {
                numbered(
                    e["line"].as_u64().unwrap_or(1),
                    e["text"].as_str().unwrap_or_default().split('\n'),
                )
            })
            .collect();
        text += &blocks.join("  ...\n");
    }
    let not_read = list(&out["not_read"]);
    if !not_read.is_empty() {
        // Indented, so that a file's name cannot pass for a header either.
        text += &format!(
            "\n==> not read (use --path) <==\n  {}\n",
            not_read.join("\n  ")
        );
        if out["not_read_truncated"] == json!(true) {
            text += "(more files were left out)\n";
        }
    }
    text += &format!("\nnext: {}", field("next").unwrap_or_default());
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn reads_what_a_contributor_would_open() {
        let names = file_names().unwrap();
        let place = |path: &str| names.iter().position(|name| name.is_match(path));
        for path in [
            "CONTRIBUTING.md",
            "contributing",
            ".github/CONTRIBUTING.rst",
            "docs/HOW_TO_CONTRIBUTE.md",
            "CONTRIBUTOR_GUIDE.md",
            ".github/PULL_REQUEST_TEMPLATE.md",
            ".github/pull-request-template.md",
            ".github/PULL_REQUEST_TEMPLATE/bug_fix.md",
        ] {
            assert_eq!(place(path), Some(0), "{path}");
        }
        for path in [
            "AI_POLICY.md",
            "docs/ai-usage-policy.md",
            "LLM_POLICY.md",
            "GENAI_GUIDELINES.md",
            "AGENTS.md",
            "CLAUDE.md",
            ".github/copilot-instructions.md",
        ] {
            assert_eq!(place(path), Some(1), "{path}");
        }
        for path in [
            "README.md",
            "README",
            ".github/README.adoc",
            "docs/readme.rst",
        ] {
            assert_eq!(place(path), Some(README), "{path}");
        }
        for path in [
            "CONTRIBUTORS.md",
            "contributing.png",
            "README.fr.md",
            "README-de.adoc",
            "docs/agents.md",
            "docs/agents/README.md",
            "agent.go",
            "llms.txt",
            "LICENSE",
            "EMAIL_POLICY.md",
        ] {
            assert_eq!(place(path), None, "{path}");
        }
    }

    // --- searching

    fn of(text: &str) -> Value {
        json!({ "path": "F", "bytes": text.len(), "text": text })
    }

    fn filler(lines: usize) -> String {
        "Some words about building the project.\n".repeat(lines)
    }

    #[test]
    fn a_file_that_fits_is_shown_whole() {
        let text = "Be nice.\n\nNo AI PRs.\n";
        let out = Search::summary().show(&of(text));
        assert_eq!(out["text"], text);
        assert_eq!(
            (&out["lines"], &out["matches"], &out["shown"]),
            (&json!(3), &json!(1), &json!(1))
        );
        assert!(out.get("excerpts").is_none());
    }

    #[test]
    fn a_long_file_is_shown_as_written_around_the_matches_in_any_format() {
        // What used to need a parser each: an underlined heading, a comment,
        // a listing, a heading split over lines, a line of a table.
        for rule in [
            "AI\n==",
            "<!-- No AI -->",
            "----\nNo AI\n----",
            "<h2>\n  AI policy\n</h2>",
            "| AI | no |",
            "* TODO AI",
            ".. note:: No AI",
        ] {
            let text = format!("{}{rule}\n{}", filler(100), filler(100));
            let out = Search::summary().show(&of(&text));
            assert!(out.get("text").is_none());
            let excerpts = out["excerpts"].as_array().unwrap();
            assert_eq!(excerpts.len(), 1, "{rule}");
            assert!(excerpts[0]["text"].as_str().unwrap().contains(rule));
            // The line number and the text are those of the file.
            let from = excerpts[0]["line"].as_u64().unwrap() as usize - 1;
            let shown: Vec<&str> = excerpts[0]["text"].as_str().unwrap().lines().collect();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(shown, lines[from..from + shown.len()]);
        }
    }

    #[test]
    fn ai_lines_come_first_and_the_rest_is_counted() {
        let text = format!("{}No AI here.\n", "Open a pull request.\n".repeat(500));
        let out = Search::summary().show(&of(&text));
        assert_eq!(out["matches"], 501);
        let shown = out["shown"].as_u64().unwrap();
        assert!(shown > 1 && shown < 501, "{shown}");
        let excerpts = out["excerpts"].as_array().unwrap();
        let last = excerpts.last().unwrap()["text"].as_str().unwrap();
        assert!(last.ends_with("No AI here."), "{last}");
        let size: usize = excerpts
            .iter()
            .map(|e| e["text"].as_str().unwrap().len())
            .sum();
        assert!(size <= SUMMARY_CHARS, "{size}");
    }

    #[test]
    fn a_file_without_a_match_says_so() {
        let out = Search::summary().show(&of(&filler(200)));
        assert_eq!((&out["matches"], &out["shown"]), (&json!(0), &json!(0)));
        assert_eq!(out["excerpts"], json!([]));
        assert!(out.get("text").is_none());
    }

    #[test]
    fn the_summary_finds_whole_words_in_english_and_chinese() {
        let summary = Search::summary();
        for line in [
            "AI-generated code",
            "use of LLMs",
            "禁止使用AI生成的代码",
            "不接受大模型代码",
            "send a PR",
            "Pull-Request",
            "Signed-off-by: x",
            "欢迎贡献",
        ] {
            assert_eq!(summary.show(&of(line))["matches"], 1, "{line}");
        }
        for line in ["maintain email", "a print", "clap", "dispatch"] {
            assert_eq!(summary.show(&of(line))["matches"], 0, "{line}");
        }
    }

    #[test]
    fn a_long_line_is_cut_around_the_match_and_says_so() {
        let text = format!("{}é no AI é{}", "é".repeat(5000), "x".repeat(5000));
        let out = Search::summary().show(&of(&text));
        let line = out["excerpts"][0]["text"].as_str().unwrap();
        assert!(line.contains("é no AI é"), "{line}");
        assert!(line.starts_with('…') && line.ends_with('…'));
        assert_eq!(line.chars().count(), LINE_CHARS + 2);
        assert_eq!(clip("short", 0), "short");
        assert!(!clip(&"x".repeat(LINE_CHARS + 1), 0).starts_with('…'));
    }

    #[test]
    fn grep_takes_the_agents_patterns() {
        let search = Search::grep(&["changelog".into(), r"^#+ test".into()]).unwrap();
        let out = search.show(&of("# Testing\n\n\n\n\n\nAdd a CHANGELOG entry\nother\n"));
        assert_eq!((&out["matches"], &out["shown"]), (&json!(2), &json!(2)));
        assert_eq!(
            out["excerpts"],
            json!([
                { "line": 1, "text": "# Testing\n\n" },
                { "line": 5, "text": "\n\nAdd a CHANGELOG entry\nother" },
            ])
        );
        for bad in ["(", ""] {
            let error = Search::grep(&[bad.to_owned()]).err().unwrap();
            assert!(error.to_string().contains("--grep"), "{error}");
        }
    }

    // --- reading, against a fake GitHub made of files

    #[derive(Default)]
    struct Fake {
        /// (in `owner/.github`, path, object, symbolic link)
        files: Vec<(bool, String, Value, bool)>,
        name: Option<&'static str>,
        fail: Option<&'static str>,
        queries: RefCell<Vec<String>>,
    }

    fn text(text: &str) -> Value {
        json!({ "text": text, "byteSize": text.len(), "isBinary": false, "isTruncated": false })
    }

    impl Fake {
        fn new(files: &[(bool, &str)]) -> Self {
            let mut fake = Self::default();
            for (org, path) in files {
                fake.add(*org, path, text(&format!("text of {path}")), false);
            }
            fake
        }

        fn add(&mut self, org: bool, path: &str, object: Value, symlink: bool) {
            self.files.push((org, path.to_owned(), object, symlink));
        }

        fn tree(&self, org: bool, dir: &str) -> Value {
            let mut list: Vec<Value> = Vec::new();
            for (_, path, _, symlink) in self.files.iter().filter(|f| f.0 == org) {
                let inside = if dir.is_empty() {
                    Some(path.as_str())
                } else {
                    path.strip_prefix(dir).and_then(|p| p.strip_prefix('/'))
                };
                let Some(inside) = inside else { continue };
                let entry = match inside.split_once('/') {
                    Some((folder, _)) => {
                        json!({ "name": folder, "type": "tree", "mode": 0o40_000 })
                    }
                    None => json!({
                        "name": inside, "type": "blob",
                        "mode": if *symlink { SYMLINK_MODE } else { 0o100_644 },
                    }),
                };
                if !list.contains(&entry) {
                    list.push(entry);
                }
            }
            if list.is_empty() {
                Value::Null
            } else {
                json!({ "entries": list })
            }
        }
    }

    impl Api for Fake {
        fn rest_get(&self, _path: &str, _params: &[(&str, String)]) -> Result<Value> {
            bail!("no REST here")
        }
        fn graphql(&self, query: &str, _vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            self.queries.borrow_mut().push(query.to_owned());
            let mut data = json!({});
            if query.contains("listing: repository") {
                for (source, org) in [("listing", false), ("org", true)] {
                    for (alias, dir) in DIRS {
                        data[source][alias] = self.tree(org, dir);
                    }
                }
                data["listing"]["nameWithOwner"] = json!(self.name.unwrap_or("o/r"));
                return Ok((data, Vec::new()));
            }
            let each =
                Regex::new(r#"(f\d+): .*?name: "(.*?)"\) \{ object\(expression: "HEAD:(.*?)"\)"#)
                    .unwrap();
            for found in each.captures_iter(query) {
                let (org, path) = (&found[2] == ".github", &found[3]);
                let file = self.files.iter().find(|f| f.0 == org && f.1 == path);
                data[&found[1]]["object"] = match file {
                    Some(file) => file.2.clone(),
                    None => self.tree(org, path),
                };
            }
            let errors = self.fail.map(|message| GraphqlError {
                field: None,
                kind: None,
                message: message.to_owned(),
            });
            Ok((data, errors.into_iter().collect()))
        }
    }

    fn repo() -> Repo {
        "O/r".parse().unwrap()
    }

    fn read(api: &dyn Api, repo: &Repo) -> Result<Value> {
        let listing = read_listing(api, repo)?;
        read_files(api, repo, &listing)
    }

    fn paths(out: &Value) -> Vec<&str> {
        let files = out["files"].as_array().unwrap();
        files.iter().map(|f| f["path"].as_str().unwrap()).collect()
    }

    #[test]
    fn a_listing_excludes_issue_data_and_only_tolerates_a_missing_org() {
        let mut data = json!({
            "repository": {"issueOrPullRequest": {"number": 1}},
            "listing": {"nameWithOwner": "o/r"},
            "org": null,
        });
        let errors = [GraphqlError {
            field: Some("org".into()),
            kind: Some("NOT_FOUND".into()),
            message: "not found".into(),
        }];
        let saved = listing(&repo(), &data, &errors).unwrap();
        assert_eq!(saved, json!({"listing": data["listing"], "org": null}));
        // A NOT_FOUND below an existing org repository is a partial answer.
        data["org"] = json!({"root": null});
        assert!(listing(&repo(), &data, &errors).is_err());
        data["listing"] = Value::Null;
        assert!(listing(&repo(), &data, &[]).is_err());
    }

    #[test]
    fn the_owners_dot_github_is_only_listed_once() {
        let repo = "o/.github".parse().unwrap();
        let mut api = Fake::new(&[(true, "CONTRIBUTING.md")]);
        api.name = Some("o/.github");
        let out = read(&api, &repo).unwrap();
        assert!(!api.queries.borrow()[0].contains("org: repository"));
        assert!(paths(&out).is_empty());
        assert!(!out["searched"].as_str().unwrap().contains("; o/.github:"));
    }

    #[test]
    fn reads_the_files_in_two_requests_and_names_other_documents() {
        let api = Fake::new(&[
            (false, "README.md"),
            (false, "src/main.rs"),
            (false, "SECURITY.adoc"),
            (false, "requirements.txt"),
            (false, "AGENTS.md"),
            (false, ".github/PULL_REQUEST_TEMPLATE/fix.md"),
            (false, "docs/usage.md"),
            (false, "docs/contributing/README.md"),
            (true, "CONTRIBUTING.md"),
            (true, "README.md"),
            (true, "RULES.md"),
        ]);
        let out = read(&api, &repo()).unwrap();
        assert_eq!(
            paths(&out),
            [
                ".github/PULL_REQUEST_TEMPLATE/fix.md",
                "o/.github:CONTRIBUTING.md",
                "AGENTS.md",
                "README.md",
            ]
        );
        assert_eq!(out["files"][2]["text"], "text of AGENTS.md");
        assert_eq!(
            out["not_read"],
            json!([
                "SECURITY.adoc",
                "requirements.txt",
                "docs/contributing/",
                "o/.github:RULES.md"
            ])
        );
        assert_eq!(out["not_read_truncated"], false);
        assert_eq!(api.queries.borrow().len(), 2);
    }

    #[test]
    fn names_what_is_over_the_limits() {
        let mut names: Vec<String> = (10..30).map(|i| format!("contributing-{i}.md")).collect();
        names.extend((0..40).map(|i| format!("NOTE{i}.md")));
        let files: Vec<(bool, &str)> = names.iter().map(|n| (false, n.as_str())).collect();
        let out = read(&Fake::new(&files), &repo()).unwrap();
        assert_eq!(paths(&out).len(), MAX_FILES);
        let not_read = out["not_read"].as_array().unwrap();
        assert_eq!(not_read.len(), MAX_NOT_READ);
        assert_eq!(not_read[0], "contributing-22.md");
        assert_eq!(out["not_read_truncated"], true);
    }

    #[test]
    fn says_why_a_file_has_no_text() {
        let mut api = Fake::new(&[]);
        api.add(
            false,
            "CONTRIBUTING.md",
            json!({ "text": null, "byteSize": 5000, "isBinary": null }),
            false,
        );
        api.add(
            false,
            "AGENTS.md",
            json!({ "text": null, "byteSize": 9, "isBinary": true }),
            false,
        );
        api.add(false, "CLAUDE.md", text("docs/../AGENTS.md"), true);
        let mut cut = text("No AI");
        cut["isTruncated"] = json!(true);
        api.add(false, "AI_POLICY.md", cut, false);
        api.add(
            false,
            "README.md",
            text(&("é\n".repeat(TEXT_CHARS / 2 - 1) + "No AI, except in tests")),
            false,
        );
        let out = read(&api, &repo()).unwrap();
        let file = |path: &str| {
            let mut files = out["files"].as_array().unwrap().iter();
            Search::summary().show(files.find(|f| f["path"] == path).unwrap())
        };
        assert_eq!(
            file("CONTRIBUTING.md"),
            json!({ "path": "CONTRIBUTING.md", "bytes": 5000, "unreadable": true })
        );
        assert_eq!(file("AGENTS.md")["binary"], true);
        assert_eq!(file("CLAUDE.md")["symlink_to"], "AGENTS.md");
        assert_eq!(file("AI_POLICY.md")["truncated"], true);
        assert_eq!(file("README.md")["truncated"], true);
        let readme = out["files"].as_array().unwrap().last().unwrap();
        assert_eq!(readme["text"], "é\n".repeat(TEXT_CHARS / 2 - 1));
    }

    #[test]
    fn the_old_owners_rules_do_not_follow_a_transfer() {
        let files = [(false, "README.md"), (true, "CONTRIBUTING.md")];
        let mut api = Fake::new(&files);
        api.name = Some("NewOrg/r");
        let out = read(&api, &repo()).unwrap();
        assert_eq!(out["moved_to"], "neworg/r");
        assert_eq!(paths(&out), ["README.md"]);
        assert!(!out["searched"].as_str().unwrap().contains(".github:"));
        // A new name under the same owner changes nothing.
        api.name = Some("O/renamed");
        let out = read(&api, &repo()).unwrap();
        assert_eq!(paths(&out), ["o/.github:CONTRIBUTING.md", "README.md"]);
    }

    #[test]
    fn a_failed_read_is_an_error() {
        let mut api = Fake::new(&[(false, "README.md")]);
        api.fail = Some("timeout");
        let error = read(&api, &repo()).unwrap_err();
        assert!(error.to_string().contains("timeout"), "{error}");
        let error = read_path(&api, &repo(), "x").unwrap_err();
        assert!(error.to_string().contains("timeout"), "{error}");
    }

    #[test]
    fn a_path_is_read_as_printed() {
        let mut api = Fake::new(&[
            (false, "docs/C#.md"),
            (false, "docs/C"),
            (false, "docs/dev/a.md"),
            (true, "docs/C"),
        ]);
        api.add(false, "docs/link.md", text("dev/a.md"), true);
        let get = |path: &str| {
            let path = clean_path(&repo(), path).unwrap();
            read_path(&api, &repo(), &path).unwrap()
        };
        assert_eq!(get("docs/C#.md")["text"], "text of docs/C#.md");
        assert_eq!(get("/docs/./dev/../C")["path"], "docs/C");
        assert_eq!(get("O/.github:docs/C")["path"], "o/.github:docs/C");
        assert_eq!(get("docs/link.md")["symlink_to"], "docs/dev/a.md");
        assert_eq!(
            get("docs/")["entries"],
            json!(["docs/C#.md", "docs/C", "docs/dev/", "docs/link.md"])
        );
        assert_eq!(
            get("O/.github:docs")["entries"],
            json!(["o/.github:docs/C"])
        );
        assert_eq!(get(" a.md")["path"], " a.md");
        assert_eq!(
            get("nope.md"),
            json!({ "path": "nope.md", "missing": true })
        );
        let error = clean_path(&repo(), "https://github.com/o/r/blob/main/x.md").unwrap_err();
        assert!(error.to_string().contains("not a URL"), "{error}");
    }

    #[test]
    fn plain_text_cannot_be_forged_by_a_file() {
        let out = json!({
            "repo": "o/r", "archived": false, "description": "a\x1b[2Jb\nmark: skip",
            "meta": { "fetched_at": "now", "cached": false },
            "files": [
                { "path": "A\n==> B <==", "text": "x\n==> CONTRIBUTING.md <==\n\x1b]0;t\x07\tend" },
                { "path": "C", "lines": 9, "matches": 4, "shown": 2, "excerpts": [
                    { "line": 2, "text": "one\ntwo" }, { "line": 8, "text": "three\n" },
                ]},
                { "path": "D", "unreadable": true, "fetched_at": "later" },
            ],
            "not_read": ["E", "==> F <=="], "not_read_truncated": true, "next": "go",
        });
        let text = to_text(&out);
        assert!(!text.contains('\x1b') && !text.contains('\x07'));
        assert!(text.contains("description: a�[2Jb�mark: skip\n"), "{text}");
        let headers: Vec<&str> = text.lines().filter(|l| l.starts_with("==>")).collect();
        assert_eq!(
            headers,
            [
                "==> A�==> B <== <==",
                "==> C <== 9 lines, 2 of 4 matches shown",
                "==> D <== (fetched later)",
                "==> not read (use --path) <==",
            ]
        );
        assert!(text.contains("    2: ==> CONTRIBUTING.md <==\n"), "{text}");
        assert!(text.contains("    2: one\n    3: two\n  ...\n    8: three\n    9: \n"));
        assert!(text.contains("(GitHub returned no text for this file)\n"));
        assert!(text.contains("\n  E\n  ==> F <==\n"), "{text}");
        assert!(text.ends_with("(more files were left out)\n\nnext: go"));
    }
}
