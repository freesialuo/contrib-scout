//! The four reads agents need, each normalized to a small JSON shape:
//! search results, a repository's open issues, one issue in full, and the
//! files where a repository states its contribution / AI policy.

use crate::gh::Api;
use crate::model::Repo;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// Open issues listed per repository (100 per request).
pub const MAX_ISSUES: usize = 1000;
/// Body excerpt kept per listed issue.
pub const EXCERPT_CHARS: usize = 280;
/// Text kept per policy file.
pub const POLICY_TEXT_CHARS: usize = 100_000;

fn truncate(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((cut, _)) => (format!("{}…", &text[..cut]), true),
        None => (text.to_owned(), false),
    }
}

fn logins(nodes: &Value) -> Value {
    names(nodes, "login")
}

fn names(nodes: &Value, field: &str) -> Value {
    let list: Vec<&str> = nodes
        .as_array()
        .map(|nodes| nodes.iter().filter_map(|n| n[field].as_str()).collect())
        .unwrap_or_default();
    json!(list)
}

// --- search -------------------------------------------------------------

pub fn search_repos(api: &dyn Api, query: &str, limit: u32, sort: Option<&str>) -> Result<Value> {
    let mut params = vec![
        ("q", query.to_owned()),
        ("per_page", limit.clamp(1, 100).to_string()),
    ];
    if let Some(sort) = sort {
        params.push(("sort", sort.to_owned()));
    }
    let body = api.rest_get("search/repositories", &params)?;
    let items: Vec<Value> = body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    json!({
                        "repo": item["full_name"],
                        "description": item["description"],
                        "stars": item["stargazers_count"],
                        "language": item["language"],
                        "topics": item["topics"],
                        "open_issues": item["open_issues_count"],
                        "pushed_at": item["pushed_at"],
                        "archived": item["archived"],
                        "fork": item["fork"],
                        "license": item["license"]["spdx_id"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "total": body["total_count"], "items": items }))
}

pub fn search_issues(api: &dyn Api, query: &str, limit: u32, sort: Option<&str>) -> Result<Value> {
    let mut params = vec![
        ("q", query.to_owned()),
        ("per_page", limit.clamp(1, 100).to_string()),
    ];
    if let Some(sort) = sort {
        params.push(("sort", sort.to_owned()));
    }
    let body = api.rest_get("search/issues", &params)?;
    let items: Vec<Value> = body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    // repository_url: https://api.github.com/repos/{owner}/{repo}
                    let repo = item["repository_url"]
                        .as_str()
                        .and_then(|url| url.split("/repos/").nth(1))
                        .unwrap_or_default();
                    json!({
                        "repo": repo,
                        "number": item["number"],
                        "title": item["title"],
                        "url": item["html_url"],
                        "state": item["state"],
                        "is_pr": item.get("pull_request").is_some(),
                        "labels": names(&item["labels"], "name"),
                        "assignees": logins(&item["assignees"]),
                        "comments": item["comments"],
                        "updated_at": item["updated_at"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "total": body["total_count"], "items": items }))
}

// --- issues -------------------------------------------------------------

const ISSUE_FIELDS: &str = "
    number title url createdAt updatedAt
    author { login }
    labels(first: 20) { nodes { name } }
    assignees(first: 5) { nodes { login } }
    comments { totalCount }
    recentComments: comments(last: 5) {
      nodes { author { login __typename } authorAssociation createdAt }
    }
    closedByPullRequestsReferences(first: 5, includeClosedPrs: false) {
      nodes { number url state isDraft author { login } }
    }";

/// Bot comments get their body cut to this length in `issue`.
const BOT_COMMENT_CHARS: usize = 600;

/// Author associations of people who speak for the project.
const MAINTAINER_ASSOCIATIONS: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];

fn is_bot(comment: &Value) -> bool {
    comment["author"]["__typename"] == "Bot"
        || comment["author"]["login"]
            .as_str()
            .is_some_and(|login| login.ends_with("[bot]"))
}

fn is_maintainer(comment: &Value) -> bool {
    comment["authorAssociation"]
        .as_str()
        .is_some_and(|a| MAINTAINER_ASSOCIATIONS.contains(&a))
}

/// From an issue's last few comments: the latest one by a human, and
/// whether a maintainer is among their authors. Bots' comments (automatic
/// analyses, CI reports) say nothing about whether anyone is on it.
fn human_activity(issue: &Value) -> (Value, bool) {
    let nodes = issue["recentComments"]["nodes"].as_array();
    let humans: Vec<&Value> = nodes.into_iter().flatten().filter(|c| !is_bot(c)).collect();
    let last = humans.last().map_or(Value::Null, |c| {
        json!({ "author": c["author"]["login"], "association": c["authorAssociation"], "at": c["createdAt"] })
    });
    (last, humans.iter().any(|c| is_maintainer(c)))
}

fn linked_prs(issue: &Value) -> Value {
    let prs: Vec<Value> = issue["closedByPullRequestsReferences"]["nodes"]
        .as_array()
        .map(|nodes| {
            nodes
                .iter()
                .map(|pr| {
                    json!({
                        "number": pr["number"], "url": pr["url"], "state": pr["state"],
                        "draft": pr["isDraft"], "author": pr["author"]["login"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!(prs)
}

fn not_found(data: &Value, errors: &[crate::gh::GraphqlError], repo: &Repo) -> Result<()> {
    if data["repository"].is_null() {
        let why = errors.first().map_or("not found", |e| e.message.as_str());
        bail!("{repo}: {why}");
    }
    Ok(())
}

/// Up to [`MAX_ISSUES`] open issues, most recently updated first.
pub fn list_issues(api: &dyn Api, repo: &Repo) -> Result<Value> {
    let query = format!(
        "query($owner: String!, $name: String!, $after: String) {{
          repository(owner: $owner, name: $name) {{
            nameWithOwner isArchived
            issues(states: OPEN, first: 100, after: $after, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{
              totalCount
              pageInfo {{ hasNextPage endCursor }}
              nodes {{ {ISSUE_FIELDS} bodyText }}
            }}
          }}
        }}"
    );
    let mut issues = Vec::new();
    let mut after = Value::Null;
    let mut head = None; // (archived, totalCount) from the first page
    loop {
        let variables = json!({ "owner": repo.owner, "name": repo.name, "after": after });
        let (data, errors) = api.graphql(&query, &variables)?;
        not_found(&data, &errors, repo)?;
        let connection = &data["repository"]["issues"];
        head.get_or_insert_with(|| {
            (
                data["repository"]["isArchived"].clone(),
                connection["totalCount"].clone(),
            )
        });
        for issue in connection["nodes"].as_array().into_iter().flatten() {
            let (excerpt, _) = truncate(
                issue["bodyText"].as_str().unwrap_or_default().trim(),
                EXCERPT_CHARS,
            );
            let (last_human, maintainer_replied) = human_activity(issue);
            issues.push(json!({
                "number": issue["number"],
                "title": issue["title"],
                "url": issue["url"],
                "author": issue["author"]["login"],
                "created_at": issue["createdAt"],
                "updated_at": issue["updatedAt"],
                "labels": names(&issue["labels"]["nodes"], "name"),
                "assignees": logins(&issue["assignees"]["nodes"]),
                "comments": issue["comments"]["totalCount"],
                "last_human_comment": last_human,
                "maintainer_replied": maintainer_replied,
                "linked_prs": linked_prs(issue),
                "excerpt": excerpt,
            }));
        }
        let page = &connection["pageInfo"];
        if issues.len() >= MAX_ISSUES || page["hasNextPage"] != json!(true) {
            break;
        }
        after = page["endCursor"].clone();
    }
    issues.truncate(MAX_ISSUES);
    let (archived, total) = head.unwrap_or_default();
    Ok(json!({ "archived": archived, "open_issues": total, "issues": issues }))
}

/// One issue with its body, the last 100 comments and linked pull requests.
pub fn issue(api: &dyn Api, repo: &Repo, number: u64) -> Result<Value> {
    let query = format!(
        "query($owner: String!, $name: String!, $number: Int!) {{
          repository(owner: $owner, name: $name) {{
            isArchived
            issueOrPullRequest(number: $number) {{
              __typename
              ... on Issue {{
                {ISSUE_FIELDS} state stateReason body
                thread: comments(last: 100) {{
                  nodes {{ author {{ login __typename }} authorAssociation createdAt body }}
                }}
              }}
              ... on PullRequest {{ number title url state }}
            }}
          }}
        }}"
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name, "number": number });
    let (data, errors) = api.graphql(&query, &variables)?;
    not_found(&data, &errors, repo)?;
    let issue = &data["repository"]["issueOrPullRequest"];
    if issue.is_null() {
        bail!("{repo}#{number}: no such issue");
    }
    if issue["__typename"] == "PullRequest" {
        bail!(
            "{repo}#{number} is a pull request, not an issue ({})",
            issue["url"]
        );
    }
    let comments: Vec<Value> = issue["thread"]["nodes"]
        .as_array()
        .map(|nodes| {
            nodes
                .iter()
                .map(|c| {
                    let bot = is_bot(c);
                    let body = c["body"].as_str().unwrap_or_default();
                    let body = if bot {
                        truncate(body, BOT_COMMENT_CHARS).0
                    } else {
                        body.to_owned()
                    };
                    json!({
                        "author": c["author"]["login"],
                        "association": c["authorAssociation"],
                        "bot": bot,
                        "created_at": c["createdAt"],
                        "body": body,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let (_, maintainer_replied) = human_activity(issue);
    Ok(json!({
        "number": issue["number"],
        "title": issue["title"],
        "url": issue["url"],
        "state": issue["state"],
        "state_reason": issue["stateReason"],
        "author": issue["author"]["login"],
        "created_at": issue["createdAt"],
        "updated_at": issue["updatedAt"],
        "labels": names(&issue["labels"]["nodes"], "name"),
        "assignees": logins(&issue["assignees"]["nodes"]),
        "linked_prs": linked_prs(issue),
        "body": issue["body"],
        "comments_total": issue["comments"]["totalCount"],
        "maintainer_replied": maintainer_replied,
        "comments": comments,
    }))
}

// --- policy files -----------------------------------------------------------

use std::collections::{HashMap, HashSet};

/// Name words (see [`words`]) of files and folders about AI and agents.
const AI_WORDS: &[&str] = &[
    "ai",
    "genai",
    "llm",
    "llms",
    "agent",
    "agents",
    "claude",
    "gemini",
    "copilot",
    "cursorrules",
];

/// Whole stems (lowercase, `-` read as `_`) of policy files whose words say
/// nothing on their own.
const POLICY_STEMS: &[&str] = &["pull_request_template", "submittingpatches"];

/// Files read from one folder below the listed directories; the rest are
/// named under `not_read`.
const MAX_FOLDER_FILES: usize = 3;

/// Extensions of files read as text. A policy-like name with any other
/// extension (`agent.go`, `agents-of-change.png`) is not a policy file.
const TEXT_EXTENSIONS: &[&str] = &[
    "md", "markdown", "mdx", "mdc", "rst", "txt", "adoc", "asciidoc", "org",
];

/// Folders looked into one level deep besides policy-like ones.
const POLICY_FOLDERS: &[&str] = &[
    "contributing",
    "contribute",
    "devel",
    "development",
    "process",
];

/// Directories listed, in the repository and in the owner's `.github`
/// repository (whose files apply to every repository of the owner).
const POLICY_DIRS: &[(&str, &str)] = &[
    ("root", ""),
    ("github", ".github"),
    ("docs", "docs"),
    ("doc", "doc"),
    ("documentation", "Documentation"),
];

/// Stems (lowercase, separators removed) of unread files that may still
/// carry rules, listed under `other_docs` wherever they are.
const RULE_DOCS: &[&str] = &[
    "codeofconduct",
    "security",
    "governance",
    "hacking",
    "development",
    "maintainers",
    "support",
];

/// Stems of root / `.github` documents that never carry contribution rules.
const NOT_RULE_DOCS: &[&str] = &[
    "readme",
    "license",
    "licence",
    "copying",
    "notice",
    "changelog",
    "changes",
    "history",
    "news",
    "authors",
    "contributors",
    "credits",
    "citation",
    "patents",
    "thirdparty",
    "requirements",
    "cmakelists",
];

/// Policy files read per answer (besides the README and `--path` files).
const MAX_FILES: usize = 12;

/// Unread documentation files named per answer.
const MAX_OTHER_DOCS: usize = 30;

/// README heading texts listed per answer, and characters kept of each.
const MAX_HEADINGS: usize = 60;
const HEADING_CHARS: usize = 100;

/// Text kept from a README's matching sections.
const README_SECTION_CHARS: usize = 8_000;

/// Outbound links listed per answer.
const MAX_LINKS: usize = 40;

/// Git's file mode of a symbolic link (`120000` in octal).
const SYMLINK_MODE: u64 = 0o120_000;

/// Characters that underline a setext / reStructuredText heading.
const UNDERLINE_CHARS: &str = "=-~^\"'*+#";

/// Hosts that serve badges, never rules.
const BADGE_HOSTS: &[&str] = &["shields.io", "badge.fury.io", "badgen.net"];

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "bmp"];

/// Extensions that make a backticked token a documentation path.
const DOC_PATH_EXTENSIONS: &[&str] = &["md", "rst", "txt", "adoc"];

/// Lowercase name without a leading dot or its last extension, and that
/// extension.
fn split_name(name: &str) -> (String, Option<String>) {
    let name = name.trim_start_matches('.').to_lowercase();
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_owned(), Some(ext.to_owned())),
        _ => (name, None),
    }
}

fn stem(name: &str) -> String {
    split_name(name).0
}

/// Lowercase words, split on every character that is not a letter or digit.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Lowercase letters and digits only: `Pull-Request_Template` -> `pullrequesttemplate`.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

fn is_ai_name(name: &str) -> bool {
    words(&stem(name))
        .iter()
        .any(|w| AI_WORDS.contains(&w.as_str()))
}

/// Whether a file stem or folder name reads like a contribution / AI policy.
/// A list of people (`CONTRIBUTORS`) does not.
fn policy_name(stem: &str) -> bool {
    let squashed = squash(stem);
    POLICY_STEMS.contains(&stem.replace('-', "_").as_str())
        || (!matches!(squashed.as_str(), "contributor" | "contributors")
            && words(stem)
                .iter()
                .any(|w| AI_WORDS.contains(&w.as_str()) || w.starts_with("contribut")))
}

fn is_text_file(name: &str) -> bool {
    split_name(name)
        .1
        .is_none_or(|ext| TEXT_EXTENSIONS.contains(&ext.as_str()))
}

fn is_policy_file(name: &str) -> bool {
    is_text_file(name) && policy_name(&stem(name))
}

/// What is read inside a folder looked into.
#[derive(Clone, Copy, PartialEq)]
enum Folder {
    /// `PULL_REQUEST_TEMPLATE/`: every template.
    Templates,
    /// `contributing/`: policy files and the folder's README / index.
    Contributing,
    /// Policy files only.
    Other,
}

fn policy_folder(name: &str) -> Option<Folder> {
    let lower = name.to_lowercase();
    if name.starts_with('.') {
        None
    } else if lower.replace('-', "_") == "pull_request_template" {
        Some(Folder::Templates)
    } else if words(&lower).iter().any(|w| w.starts_with("contribut")) && policy_name(&lower) {
        Some(Folder::Contributing)
    } else if policy_name(&lower) || POLICY_FOLDERS.contains(&lower.as_str()) {
        Some(Folder::Other)
    } else {
        None
    }
}

/// Whether an unread file in a listed directory (`dir`) may still carry
/// rules: code of conduct, security, governance, ..., or any document in
/// the root or `.github/`.
fn is_other_doc(name: &str, dir: &str) -> bool {
    let (stem, ext) = split_name(name);
    let squashed = squash(&stem);
    if RULE_DOCS.iter().any(|d| squashed.starts_with(d)) {
        return is_text_file(name);
    }
    (dir.is_empty() || dir == ".github")
        && ext.is_some_and(|ext| matches!(ext.as_str(), "md" | "markdown" | "rst" | "txt" | "adoc"))
        && !NOT_RULE_DOCS.iter().any(|d| squashed.starts_with(d))
}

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

/// A `--path` as a repository path: no `./`, leading `/`, `..` or `#anchor`.
/// [`policy_files`] applies it; the cache key may too.
pub fn clean_path(path: &str) -> String {
    normalize(path.trim().split('#').next().unwrap_or_default())
}

fn entries(tree: &Value) -> impl Iterator<Item = &Value> {
    tree["entries"].as_array().into_iter().flatten()
}

// --- README sections

struct Heading {
    /// Index of the heading's (title) line.
    line: usize,
    level: usize,
    text: String,
}

/// A heading's text: Markdown images dropped, links reduced to their text,
/// tags removed, whitespace collapsed.
fn heading_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let image = rest[..open].ends_with('!');
        out.push_str(&rest[..if image { open - 1 } else { open }]);
        let link = &rest[open..];
        let span = closing_bracket(link.as_bytes(), 0)
            .filter(|&close| link[close + 1..].starts_with('('))
            .and_then(|close| {
                let (_, end) = destination(link, close + 2)?;
                Some((close, end + link[end..].find(')')? + 1))
            });
        match span {
            Some((close, end)) => {
                if !image {
                    out.push_str(&heading_text(&link[1..close]));
                }
                rest = &link[end..];
            }
            None => {
                out.push('[');
                rest = &link[1..];
            }
        }
    }
    out.push_str(rest);
    strip_tags(&out)
}

/// Tags removed, whitespace collapsed.
fn strip_tags(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn atx_heading(line: &str) -> Option<(usize, String)> {
    let hashes = line.len() - line.trim_start_matches('#').len();
    let rest = &line[hashes..];
    if !(1..=6).contains(&hashes) || !rest.starts_with([' ', '\t']) {
        return None;
    }
    let text = heading_text(rest.trim().trim_end_matches('#'));
    (!text.is_empty()).then_some((hashes, text))
}

fn html_heading(line: &str) -> Option<(usize, String)> {
    let rest = line
        .get(..2)?
        .eq_ignore_ascii_case("<h")
        .then(|| &line[2..])?;
    let level = rest.chars().next()?.to_digit(10)? as usize;
    if !(1..=6).contains(&level) || !rest[1..].starts_with(['>', ' ']) {
        return None;
    }
    let text = heading_text(line);
    (!text.is_empty()).then_some((level, text))
}

/// The character of a setext / reStructuredText underline (`-----`).
fn underline(line: &str) -> Option<char> {
    let text = line.trim();
    let first = text.chars().next()?;
    (line.len() - line.trim_start().len() <= 3
        && text.len() >= 3
        && UNDERLINE_CHARS.contains(first)
        && text.chars().all(|c| c == first))
    .then_some(first)
}

/// ATX (`## x`), underlined and `<h2>` headings outside fenced code.
/// Underline levels follow the order the characters first appear in (in
/// Markdown `=` is 1 and `-` is 2).
fn headings(lines: &[&str], markdown: bool) -> Vec<Heading> {
    let mut found = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut underlines: Vec<char> = if markdown { vec!['=', '-'] } else { Vec::new() };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let indented = line.len() - line.trim_start_matches(' ').len() > 3;
        let text = line.trim();
        i += 1;
        if let Some((mark, len)) = fence {
            if !indented && text.len() >= len && text.chars().all(|c| c == mark) {
                fence = None;
            }
            continue;
        }
        if indented || text.is_empty() {
            continue;
        }
        if text.starts_with("```") || text.starts_with("~~~") {
            let mark = text.chars().next().unwrap_or('`');
            fence = Some((mark, text.len() - text.trim_start_matches(mark).len()));
            continue;
        }
        if let Some((level, text)) = atx_heading(text).or_else(|| html_heading(text)) {
            found.push(Heading {
                line: i - 1,
                level,
                text,
            });
            continue;
        }
        let next = lines.get(i).and_then(|next| underline(next));
        if let (None, Some(mark)) = (underline(line), next) {
            let level = match underlines.iter().position(|&c| c == mark) {
                Some(position) => position + 1,
                None => {
                    underlines.push(mark);
                    underlines.len()
                }
            };
            found.push(Heading {
                line: i - 1,
                level,
                text: heading_text(text),
            });
            i += 1;
        }
    }
    found
}

/// Whether a README heading introduces contribution or AI rules.
fn heading_matches(text: &str) -> bool {
    ["贡献", "貢獻", "貢献"].iter().any(|w| text.contains(w))
        || words(text).iter().any(|w| {
            (w.starts_with("contribu") && w != "contributor" && w != "contributors")
                || matches!(
                    w.as_str(),
                    "ai" | "llm"
                        | "llms"
                        | "genai"
                        | "agent"
                        | "agents"
                        | "copilot"
                        | "generative"
                        | "hacking"
                )
        })
}

struct Readme {
    /// Texts of the headings whose sections were kept.
    matched: Vec<String>,
    /// Those sections, each up to the next heading of the same or a higher level.
    text: String,
    /// Every heading text (up to [`MAX_HEADINGS`]).
    headings: Vec<String>,
}

fn readme_sections(readme: &str, markdown: bool) -> Readme {
    let lines: Vec<&str> = readme.lines().collect();
    let found = headings(&lines, markdown);
    let mut matched = Vec::new();
    let mut parts = Vec::new();
    let mut covered = 0;
    for (k, heading) in found.iter().enumerate() {
        if heading.line < covered || !heading_matches(&heading.text) {
            continue;
        }
        let end = found[k + 1..]
            .iter()
            .find(|next| next.level <= heading.level)
            .map_or(lines.len(), |next| next.line);
        let mut section = &lines[heading.line..end];
        // Blank lines and the next heading's overline.
        while let [rest @ .., last] = section {
            if rest.is_empty() || !(last.trim().is_empty() || underline(last).is_some()) {
                break;
            }
            section = rest;
        }
        parts.push(section.join("\n"));
        matched.push(heading.text.clone());
        covered = end;
    }
    Readme {
        matched,
        text: parts.join("\n\n"),
        headings: found
            .iter()
            .take(MAX_HEADINGS)
            .map(|h| h.text.chars().take(HEADING_CHARS).collect())
            .collect(),
    }
}

// --- links

/// Index of the `]` closing the `[` at `open`, within one paragraph.
fn closing_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, &b) in bytes.iter().enumerate().skip(open).take(1000) {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\n' if bytes.get(i + 1) == Some(&b'\n') => return None,
            _ => {}
        }
    }
    None
}

/// End of a URL starting at `start`: whitespace, quotes, brackets, or a
/// `)` that closes nothing opened inside it; trailing punctuation dropped.
fn url_end(text: &str, start: usize) -> usize {
    let mut depth = 0;
    let mut end = text.len();
    for (i, c) in text[start..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => {
                end = start + i;
                break;
            }
            ')' => depth -= 1,
            c if c.is_whitespace()
                || "<>\"'`[]|\\{}".contains(c)
                || "，。、；：（）「」".contains(c) =>
            {
                end = start + i;
                break;
            }
            _ => {}
        }
    }
    start
        + text[start..end]
            .trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_'])
            .len()
}

/// The destination of a Markdown link whose `(` ends at `start`, and where
/// it ends.
fn destination(text: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &text[start..];
    let begin = start + rest.len() - rest.trim_start().len();
    if let Some(inner) = text[begin..].strip_prefix('<') {
        let len = inner.find('>')?;
        return Some((&inner[..len], begin + 1 + len));
    }
    let mut depth = 0;
    for (i, c) in text[begin..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            c if c == ')' || c.is_whitespace() => {
                return (i > 0).then(|| (&text[begin..begin + i], begin + i));
            }
            _ => {}
        }
    }
    None
}

fn at_line_start(text: &str, at: usize) -> bool {
    let line = &text[..at];
    let line = &line[line.rfind('\n').map_or(0, |i| i + 1)..];
    line.len() <= 3 && line.chars().all(|c| c == ' ')
}

/// How a link target was written.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Written {
    /// A Markdown / HTML link, reference definition or bare URL.
    Link,
    /// A backticked token.
    Code,
    /// A plain-text token with a `/`, kept only when it names a listed file.
    Plain,
}

/// Link targets in `text`, in order: Markdown links (not images or
/// badges), reference definitions, HTML `href`s, bare URLs (not those
/// inside another link), backticked tokens and plain tokens with a `/`.
fn raw_links(text: &str) -> Vec<(String, Written)> {
    let bytes = text.as_bytes();
    let mut found: Vec<(usize, String, Written)> = Vec::new();
    // Byte ranges already read as a link target.
    let mut taken: Vec<(usize, usize)> = Vec::new();
    for (open, _) in text.match_indices('[') {
        let Some(close) = closing_bracket(bytes, open) else {
            continue;
        };
        let image = open > 0 && bytes[open - 1] == b'!';
        match bytes.get(close + 1) {
            Some(b'(') => {
                let Some((target, end)) = destination(text, close + 2) else {
                    continue;
                };
                taken.push((close + 2, end));
                let label = text[open + 1..close].trim();
                let badge = label.starts_with("![") && label.ends_with(')');
                if !image && !badge {
                    found.push((open, target.to_owned(), Written::Link));
                }
            }
            Some(b':') if !image && at_line_start(text, open) => {
                let rest = &text[close + 2..];
                let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
                if let Some(target) = line.split_whitespace().next() {
                    taken.push((close + 2, close + 2 + line.len()));
                    found.push((open, target.to_owned(), Written::Link));
                }
            }
            _ => {}
        }
    }
    for attribute in ["href=", "src="] {
        for (at, _) in text.match_indices(attribute) {
            let start = at + attribute.len();
            let Some(quote) = text[start..]
                .chars()
                .next()
                .filter(|c| matches!(c, '"' | '\''))
            else {
                continue;
            };
            let Some(len) = text[start + 1..].find(quote) else {
                continue;
            };
            taken.push((start + 1, start + 1 + len));
            if attribute == "href=" {
                found.push((
                    at,
                    text[start + 1..start + 1 + len].to_owned(),
                    Written::Link,
                ));
            }
        }
    }
    let mut starts: Vec<usize> = text
        .match_indices("https://")
        .chain(text.match_indices("http://"))
        .map(|(i, _)| i)
        .collect();
    starts.sort_unstable();
    for start in starts {
        if taken.iter().any(|&(from, to)| from <= start && start < to) {
            continue;
        }
        let end = url_end(text, start);
        taken.push((start, end));
        found.push((start, text[start..end].to_owned(), Written::Link));
    }
    let mut offset = 0;
    let mut fenced = false;
    for line in text.split('\n') {
        let fence = line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~");
        fenced ^= fence;
        if !fence && !fenced {
            let mut at = offset;
            for (k, part) in line.split('`').enumerate() {
                if k % 2 == 1 && !part.is_empty() && !part.contains(char::is_whitespace) {
                    found.push((at, part.to_owned(), Written::Code));
                }
                at += part.len() + 1;
            }
        }
        let mut at = offset;
        for token in line.split([' ', '\t']) {
            let path = token.trim_matches(|c: char| !(c.is_alphanumeric() || "/._-".contains(c)));
            if path.contains('/')
                && !token.contains("://")
                && !taken.iter().any(|&(from, to)| from <= at && at < to)
            {
                found.push((at, path.to_owned(), Written::Plain));
            }
            at += token.len() + 1;
        }
        offset += line.len() + 1;
    }
    found.sort_by_key(|(at, _, _)| *at);
    found
        .into_iter()
        .map(|(_, target, code)| (target, code))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Link {
    /// A path in the repository, usable with `--path`.
    Repo(String),
    /// Anything else.
    Web(String),
}

fn is_image(target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or_default();
    split_name(path.rsplit('/').next().unwrap_or_default())
        .1
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.as_str()))
}

/// The path of a `https://github.com/{repo}/blob|tree/{ref}/{path}` URL.
fn own_path(url: &str, repo: &Repo) -> Option<String> {
    let mut parts = url.split_once("://")?.1.splitn(6, '/');
    let host = parts.next()?;
    let (owner, name, kind, _ref, path) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    let path = normalize(path.split(['#', '?']).next().unwrap_or_default());
    (matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "www.github.com"
    ) && owner.eq_ignore_ascii_case(&repo.owner)
        && name.eq_ignore_ascii_case(&repo.name)
        && matches!(kind, "blob" | "tree")
        && !path.is_empty())
    .then_some(path)
}

/// A raw target found in the file at `path`: external URLs as they are,
/// repository targets resolved against the file's directory, without
/// `#anchor` or `?query`. Backticked and plain tokens are read from the root
/// unless they start with `./` or `../`; a backticked one must end in a
/// documentation extension or name a listed text file, a plain one must name
/// a listed file. `known` holds every listed repository file.
fn classify(
    raw: &str,
    written: Written,
    path: &str,
    repo: &Repo,
    known: &HashSet<String>,
) -> Option<Link> {
    let raw = raw.trim().trim_start_matches('<').trim_end_matches('>');
    if raw.is_empty() || raw.starts_with('#') || raw.contains(char::is_whitespace) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        if let Some(path) = own_path(raw, repo) {
            return Some(Link::Repo(path));
        }
        let host = lower.split("://").nth(1)?.split(['/', '?', '#']).next()?;
        let badge = BADGE_HOSTS
            .iter()
            .any(|b| host == *b || host.ends_with(&format!(".{b}")));
        return (!badge && !is_image(&lower)).then(|| Link::Web(raw.to_owned()));
    }
    // mailto:, tel:, data:, other schemes.
    if raw
        .find(':')
        .is_some_and(|colon| !raw[..colon].contains('/'))
    {
        return None;
    }
    let token = written != Written::Link;
    if token
        && !raw
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-#".contains(c))
    {
        return None;
    }
    let target = raw.split(['#', '?']).next().unwrap_or_default();
    let resolved = if let Some(rooted) = target.strip_prefix('/') {
        normalize(rooted)
    } else if token && !target.starts_with("./") && !target.starts_with("../") {
        normalize(target)
    } else {
        normalize(&join(parent(path), target))
    };
    if resolved.is_empty() || is_image(&resolved) {
        return None;
    }
    let name = resolved.rsplit('/').next().unwrap_or_default();
    let listed = known.contains(&resolved);
    let keep = match written {
        Written::Link => true,
        Written::Code => {
            split_name(name)
                .1
                .is_some_and(|ext| DOC_PATH_EXTENSIONS.contains(&ext.as_str()))
                || (listed && is_text_file(name))
        }
        Written::Plain => listed,
    };
    keep.then_some(Link::Repo(resolved))
}

// --- the answer

/// One file to read.
struct Wanted {
    /// In the owner's `.github` repository.
    org: bool,
    path: String,
    /// The repository's README, read for its matching sections.
    readme: bool,
    /// Asked for with `--path`: always read, whole.
    extra: bool,
    ai: bool,
    symlink: bool,
}

/// What the listing request found.
#[derive(Default)]
struct Listing {
    /// Policy files and the README, in listing order.
    wanted: Vec<Wanted>,
    readme: Option<String>,
    rule_docs: Vec<String>,
    other_docs: Vec<String>,
    /// Every repository file seen, and those that are symbolic links.
    known: HashSet<String>,
    symlinks: HashSet<String>,
}

impl Listing {
    fn file(&mut self, org: bool, dir: &str, entry: &Value, folder: Option<Folder>) {
        let Some(name) = entry["name"].as_str() else {
            return;
        };
        let path = join(dir, name);
        let symlink = entry["mode"].as_u64() == Some(SYMLINK_MODE);
        if !org {
            self.known.insert(path.clone());
            if symlink {
                self.symlinks.insert(path.clone());
            }
        }
        let stem = stem(name);
        // `README.md`, `readme.rst`, `README`; not `README.cross`. A README
        // that is a symbolic link is reported as one, with its target.
        let root_readme = !org && dir.is_empty() && stem == "readme" && is_text_file(name);
        let readme = root_readme && !symlink && self.readme.is_none();
        let policy = (root_readme && symlink)
            || match folder {
                Some(Folder::Templates) => is_text_file(name),
                Some(Folder::Contributing) => {
                    is_policy_file(name)
                        || (is_text_file(name) && matches!(stem.as_str(), "readme" | "index"))
                }
                _ => is_policy_file(name),
            };
        if readme {
            self.readme = Some(path.clone());
        } else if !policy {
            if !org && folder.is_none() && is_other_doc(name, dir) {
                let squashed = squash(&stem);
                if RULE_DOCS.iter().any(|d| squashed.starts_with(d)) {
                    self.rule_docs.push(path);
                } else {
                    self.other_docs.push(path);
                }
            }
            return;
        }
        self.wanted.push(Wanted {
            org,
            path,
            readme,
            extra: false,
            ai: !readme && is_ai_name(name),
            symlink,
        });
    }
}

fn list(data: &Value) -> Listing {
    let mut listing = Listing::default();
    for (org, source) in [(false, "repository"), (true, "org")] {
        for (alias, dir) in POLICY_DIRS {
            for entry in entries(&data[source][alias]) {
                match entry["type"].as_str() {
                    Some("blob") => listing.file(org, dir, entry, None),
                    Some("tree") => {
                        let name = entry["name"].as_str().unwrap_or_default();
                        let Some(folder) = policy_folder(name) else {
                            continue;
                        };
                        let path = join(dir, name);
                        for child in entries(&entry["object"]) {
                            if child["type"] == "blob" {
                                listing.file(org, &path, child, Some(folder));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    listing
}

/// The policy files of `repo` and of `{owner}/.github`, the README's
/// contribution / AI sections, and any `extra` repository paths, in two
/// requests: one lists the directories, one reads the files.
pub fn policy_files(api: &dyn Api, repo: &Repo, extra: &[String]) -> Result<Value> {
    let tree = |alias: &str, dir: &str| {
        format!(
            "{alias}: object(expression: {}) {{ ... on Tree {{ entries {{ name type mode object {{ ... on Tree {{ entries {{ name type mode }} }} }} }} }} }}",
            serde_json::to_string(&format!("HEAD:{dir}")).unwrap_or_default()
        )
    };
    let trees: String = POLICY_DIRS
        .iter()
        .map(|(alias, dir)| tree(alias, dir))
        .collect::<Vec<_>>()
        .join("\n");
    // The repository may itself be the owner's `.github`.
    let with_org = !repo.name.eq_ignore_ascii_case(".github");
    let org = if with_org {
        format!("org: repository(owner: $owner, name: \".github\") {{ {trees} }}")
    } else {
        String::new()
    };
    let query = format!(
        "query($owner: String!, $name: String!) {{
          repository(owner: $owner, name: $name) {{ nameWithOwner isArchived pushedAt isFork parent {{ nameWithOwner }} {trees} }}
          {org}
        }}"
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name });
    let (data, errors) = api.graphql(&query, &variables)?;
    not_found(&data, &errors, repo)?;
    // Only a missing `owner/.github` is expected. Any other error would turn
    // a failed read into an incomplete answer cached for everyone.
    if let Some(error) = errors
        .iter()
        .find(|e| !(e.field.as_deref() == Some("org") && e.kind.as_deref() == Some("NOT_FOUND")))
    {
        bail!(
            "{repo}: listing policy directories failed: {}",
            error.message
        );
    }

    let Listing {
        mut wanted,
        readme: readme_path,
        rule_docs,
        other_docs,
        known,
        symlinks,
    } = list(&data);
    let mut extras: Vec<String> = Vec::new();
    for path in extra.iter().map(|p| clean_path(p)) {
        if !extras.contains(&path) {
            extras.push(path);
        }
    }
    for path in &extras {
        match wanted.iter_mut().find(|w| !w.org && w.path == *path) {
            // Asked for by name: the whole file, not just its sections.
            Some(w) => {
                w.readme = false;
                w.extra = true;
            }
            None => wanted.push(Wanted {
                org: false,
                path: path.clone(),
                readme: false,
                extra: true,
                ai: is_ai_name(path.rsplit('/').next().unwrap_or_default()),
                symlink: symlinks.contains(path),
            }),
        }
    }
    let shown = |org: bool, path: &str| {
        if org {
            format!("https://github.com/{}/.github/blob/HEAD/{path}", repo.owner)
        } else {
            path.to_owned()
        }
    };

    // At most MAX_FILES policy files, MAX_FOLDER_FILES of them from any one
    // folder looked into: the root's before deeper ones, AI files before the
    // rest; the others are named under `not_read`.
    let mut ranked: Vec<usize> = (0..wanted.len())
        .filter(|&i| !wanted[i].readme && !wanted[i].extra)
        .collect();
    ranked.sort_by_key(|&i| {
        (
            wanted[i].path.matches('/').count(),
            !wanted[i].ai,
            wanted[i].org,
        )
    });
    let mut dropped: HashSet<usize> = HashSet::new();
    let mut not_read: Vec<String> = Vec::new();
    let mut per_folder: HashMap<(bool, &str), usize> = HashMap::new();
    let mut kept = 0;
    for &i in &ranked {
        let w = &wanted[i];
        let folder = parent(&w.path);
        let folder_full = !POLICY_DIRS.iter().any(|(_, dir)| *dir == folder) && {
            let count = per_folder.entry((w.org, folder)).or_default();
            *count += 1;
            *count > MAX_FOLDER_FILES
        };
        if folder_full || kept == MAX_FILES {
            dropped.insert(i);
            not_read.push(shown(w.org, &w.path));
        } else {
            kept += 1;
        }
    }
    let mut index = 0;
    wanted.retain(|_| {
        index += 1;
        !dropped.contains(&(index - 1))
    });

    let mut files = Vec::new();
    // (from a --path or AI file, external, target), in reading order.
    let mut found_links: Vec<(bool, Link)> = Vec::new();
    let mut readme_headings: Vec<String> = Vec::new();
    // Repository paths whose whole text is in the answer.
    let mut answered: HashSet<String> = HashSet::new();
    let org_repo = Repo {
        owner: repo.owner.clone(),
        name: ".github".to_owned(),
    };
    let no_files: HashSet<String> = HashSet::new();
    if !wanted.is_empty() {
        let blobs: Vec<String> = wanted
            .iter()
            .enumerate()
            .map(|(i, w)| {
                format!(
                    "f{i}: repository(owner: $owner, name: {}) {{ object(expression: {}) {{ ... on Blob {{ text byteSize isBinary }} ... on Tree {{ entries {{ name type }} }} }} }}",
                    serde_json::to_string(if w.org { ".github" } else { repo.name.as_str() }).unwrap_or_default(),
                    serde_json::to_string(&format!("HEAD:{}", w.path)).unwrap_or_default(),
                )
            })
            .collect();
        let query = format!("query($owner: String!) {{ {} }}", blobs.join("\n"));
        let (blob_data, errors) = api.graphql(&query, &json!({ "owner": repo.owner }))?;
        // A missing file is a null object, not an error; an error means a read
        // failed, and caching the rest would hide that file for a day.
        if let Some(error) = errors.first() {
            bail!("{repo}: reading policy files failed: {}", error.message);
        }
        let object = |i: usize| &blob_data[format!("f{i}")]["object"];
        // Symbolic links: their text is the target path.
        let targets: HashMap<usize, String> = wanted
            .iter()
            .enumerate()
            .filter(|(i, w)| w.symlink && object(*i)["entries"].is_null())
            .filter_map(|(i, w)| {
                let target = object(i)["text"].as_str()?.trim();
                Some((i, normalize(&join(parent(&w.path), target))))
            })
            .collect();
        let readme_whole = targets
            .iter()
            .any(|(&i, target)| !wanted[i].org && Some(target) == readme_path.as_ref());
        let mut seen: HashMap<&str, String> = HashMap::new();
        for (i, w) in wanted.iter().enumerate() {
            let blob = object(i);
            let source = if w.org {
                format!("{}/.github", repo.owner)
            } else {
                repo.key()
            };
            let path = &w.path;
            if blob.is_null() {
                if w.extra {
                    files.push(json!({ "source": source, "path": path, "missing": true }));
                }
                continue;
            }
            if let Some(list) = blob["entries"].as_array() {
                let names: Vec<String> = list
                    .iter()
                    .filter_map(|e| {
                        let name = e["name"].as_str()?;
                        Some(if e["type"] == "tree" {
                            format!("{name}/")
                        } else {
                            name.to_owned()
                        })
                    })
                    .collect();
                files.push(json!({ "source": source, "path": path, "is_directory": true, "entries": names }));
                continue;
            }
            if blob["isBinary"] == json!(true) {
                files.push(json!({ "source": source, "path": path, "binary": true, "file_bytes": blob["byteSize"] }));
                continue;
            }
            if let Some(target) = targets.get(&i) {
                let read = wanted
                    .iter()
                    .any(|other| other.org == w.org && other.path == *target)
                    || (!w.org && Some(target) == readme_path.as_ref());
                let target_shown = shown(w.org, target);
                if !read && !not_read.contains(&target_shown) {
                    not_read.push(target_shown);
                }
                files.push(json!({ "source": source, "path": path, "symlink_to": target }));
                continue;
            }
            let full = blob["text"].as_str().unwrap_or_default();
            if !w.org && Some(path) == readme_path.as_ref() {
                let markdown = matches!(
                    split_name(path).1.as_deref(),
                    Some("md" | "markdown" | "mdx")
                );
                let parts = readme_sections(full, markdown);
                readme_headings = parts.headings;
                if w.readme {
                    let (text, section) = if !parts.matched.is_empty() {
                        (parts.text, json!(parts.matched.join("; ")))
                    } else if readme_whole {
                        // An agent instructions file links here: all of it is the rule.
                        (full.to_owned(), Value::Null)
                    } else {
                        continue;
                    };
                    let (text, truncated) = truncate(&text, README_SECTION_CHARS);
                    for (raw, written) in raw_links(&text) {
                        if let Some(link) = classify(&raw, written, path, repo, &known) {
                            found_links.push((false, link));
                        }
                    }
                    files.push(json!({
                        "source": source,
                        "path": path,
                        "section": section,
                        "file_bytes": blob["byteSize"],
                        "truncated": truncated,
                        "text": text,
                    }));
                    continue;
                }
            }
            let shown_path = shown(w.org, path);
            if let Some(first) = seen.get(full) {
                files.push(json!({ "source": source, "path": path, "same_as": first }));
                if !w.org {
                    answered.insert(path.clone());
                }
                continue;
            }
            seen.insert(full, shown_path);
            if !w.org {
                answered.insert(path.clone());
            }
            let (text, truncated) = truncate(full, POLICY_TEXT_CHARS);
            // A file of `owner/.github` links within that repository.
            let (home, listed) = if w.org {
                (&org_repo, &no_files)
            } else {
                (repo, &known)
            };
            for (raw, written) in raw_links(&text) {
                match classify(&raw, written, path, home, listed) {
                    Some(Link::Repo(target)) if w.org => {
                        found_links.push((w.extra || w.ai, Link::Web(shown(true, &target))));
                    }
                    Some(link) => found_links.push((w.extra || w.ai, link)),
                    None => {}
                }
            }
            files.push(json!({
                "source": source,
                "path": path,
                "section": Value::Null,
                "file_bytes": blob["byteSize"],
                "truncated": truncated,
                "text": text,
            }));
        }
    }

    // Links from --path and AI files first, repository paths before URLs;
    // none to a file whose whole text is already here.
    found_links.sort_by_key(|(first, link)| (!first, matches!(link, Link::Web(_))));
    let mut unique: HashSet<Link> = HashSet::new();
    let mut outbound: Vec<String> = Vec::new();
    for (_, link) in found_links {
        if matches!(&link, Link::Repo(path) if answered.contains(path))
            || !unique.insert(link.clone())
        {
            continue;
        }
        let (Link::Repo(target) | Link::Web(target)) = link;
        outbound.push(target);
    }
    let links_truncated = outbound.len() > MAX_LINKS;
    outbound.truncate(MAX_LINKS);

    let docs: Vec<String> = rule_docs
        .into_iter()
        .chain(other_docs)
        .take(MAX_OTHER_DOCS)
        .collect();
    let mut searched = format!(
        "{}: /, .github/, docs/, doc/, Documentation/ (and one level into PR-template, contributing, AI and process folders)",
        repo.key()
    );
    if with_org {
        searched += &format!("; {}/.github: the same", repo.owner);
    }
    searched += "; README sections on contributing / AI";
    let meta = &data["repository"];
    let fork_of = if meta["isFork"] == json!(true) {
        json!(meta["parent"]["nameWithOwner"]
            .as_str()
            .map(str::to_ascii_lowercase))
    } else {
        Value::Null
    };
    let moved_to = meta["nameWithOwner"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .filter(|name| *name != repo.key());
    Ok(json!({
        "archived": meta["isArchived"],
        "pushed_at": meta["pushedAt"],
        "fork_of": fork_of,
        "moved_to": moved_to,
        "searched": searched,
        "files": files,
        "not_read": not_read,
        "other_docs": docs,
        "readme_headings": readme_headings,
        "links": outbound,
        "links_truncated": links_truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::GraphqlError;
    use std::cell::RefCell;

    #[test]
    fn matches_policy_names() {
        for name in [
            "CONTRIBUTING.md",
            "contributing.rst",
            "CONTRIBUTING",
            "AI-POLICY.md",
            "ai-policy.md",
            "LLM_POLICY.md",
            "AGENTS.md",
            "CLAUDE.md",
            "CLAUDE.local.md",
            "GEMINI.md",
            ".cursorrules",
            "copilot-instructions.md",
            "pull_request_template.md",
            "PULL_REQUEST_TEMPLATE.md",
            // Missed by the old whitelist in real repositories.
            "AGENT_POLICY.md",
            "AI-USAGE-POLICY.md",
            "GENAI_POLICY.md",
            "GENAI_GUIDELINES.md",
            "AI_GUIDELINES.md",
            "AI_DISCLOSURE.md",
            "CONTRIBUTING_GUIDE.md",
            "CONTRIBUTE.md",
            "SubmittingPatches",
            "CONTRIBUTOR_GUIDE.md",
            "ai_policy_old_notes",
            "llms.txt",
            // Known false positive, accepted.
            "PASSWORD_AGENTS.md",
        ] {
            assert!(is_policy_file(name), "{name}");
        }
        for name in [
            "README.md",
            "LICENSE",
            "Cargo.toml",
            "CONTRIBUTORS.md",
            "contributors.txt",
            "CODE_OF_CONDUCT.md",
            "MAINTAINING.md",
            // Only the exact stem: Linux's 40 KB process document is linked instead.
            "submitting-patches.rst",
            // Not text: an image or source file is never a policy.
            "agents-of-change.png",
            "agent.go",
        ] {
            assert!(!is_policy_file(name), "{name}");
        }
        assert!(is_ai_name("AI_GUIDELINES.md") && is_ai_name(".cursorrules"));
        assert!(!is_ai_name("CONTRIBUTING.md"));
    }

    #[test]
    fn picks_folders_to_look_into() {
        for (name, folder) in [
            ("PULL_REQUEST_TEMPLATE", Some(Folder::Templates)),
            ("contributing", Some(Folder::Contributing)),
            ("contributor-docs", Some(Folder::Contributing)),
            ("devel", Some(Folder::Other)),
            ("process", Some(Folder::Other)),
            ("ai", Some(Folder::Other)),
            (".agents", None),
            (".claude", None),
            ("src", None),
            ("contributors", None),
        ] {
            assert!(policy_folder(name) == folder, "{name}");
        }
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate("héllo", 2), ("hé…".to_owned(), true));
        assert_eq!(truncate("hi", 2), ("hi".to_owned(), false));
    }

    #[test]
    fn finds_readme_sections() {
        // (README, Markdown, matched headings, kept text)
        let cases: &[(&str, bool, &[&str], &str)] = &[
            (
                "# Tool\nintro\n## Install\nx\n## Contributing\nPRs welcome!\n### Setup\nrun it\n## License\nMIT\n",
                true,
                &["Contributing"],
                "## Contributing\nPRs welcome!\n### Setup\nrun it",
            ),
            (
                "# T\n## Contributors\navatars\n## Contributing\nPRs welcome\n## License\nMIT",
                true,
                &["Contributing"],
                "## Contributing\nPRs welcome",
            ),
            (
                "# pugixml\nintro\n## AI policy\nAI-generated pull requests will be closed.\n",
                true,
                &["AI policy"],
                "## AI policy\nAI-generated pull requests will be closed.",
            ),
            (
                "## Contributing\nrun:\n```bash\n# Install dependencies\nnpm i\n```\n~~~c\n#include <x>\n~~~\nthen PR\n## License\nx",
                true,
                &["Contributing"],
                "## Contributing\nrun:\n```bash\n# Install dependencies\nnpm i\n```\n~~~c\n#include <x>\n~~~\nthen PR",
            ),
            (
                "Tool\n====\nintro\n\nContributing\n------------\nPRs welcome\n\nLicense\n-------\nMIT",
                true,
                &["Contributing"],
                "Contributing\n------------\nPRs welcome",
            ),
            (
                "=====\nnumpy\n=====\nintro\n\nContributing\n============\nsee guide\n\nSub\n---\nmore\n\n=======\nLicense\n=======\nBSD",
                false,
                &["Contributing"],
                "Contributing\n============\nsee guide\n\nSub\n---\nmore",
            ),
            (
                "<h1 align=\"center\">X</h1>\n<h2>Contributing</h2>\nsend PRs\n<h2>License</h2>\nMIT",
                true,
                &["Contributing"],
                "<h2>Contributing</h2>\nsend PRs",
            ),
            (
                "# T\n  ## Contributing\nok\n    ## not a heading\nstill\n## Next",
                true,
                &["Contributing"],
                "  ## Contributing\nok\n    ## not a heading\nstill",
            ),
            ("# 项目\n## 贡献\n欢迎\n## 许可\nMIT", true, &["贡献"], "## 贡献\n欢迎"),
            (
                "# T\n## Contributing\nx\n### AI use\ny\n## License\nz",
                true,
                &["Contributing"],
                "## Contributing\nx\n### AI use\ny",
            ),
            (
                "# T\n## AI Policy\nno AI\n## Install\nx\n## Contributing\nPRs\n",
                true,
                &["AI Policy", "Contributing"],
                "## AI Policy\nno AI\n\n## Contributing\nPRs",
            ),
            ("# Tool\n#hashtag contributing\n", true, &[], ""),
            ("# T\n## Install\nx", true, &[], ""),
        ];
        for (readme, markdown, matched, text) in cases {
            let parts = readme_sections(readme, *markdown);
            assert_eq!(parts.matched, *matched, "{readme}");
            assert_eq!(parts.text, *text, "{readme}");
        }
        // Badges and link targets are not part of a heading's text.
        assert_eq!(
            readme_sections(
                "# pugixml [![Actions Status](https://x/badge.svg)](https://x) [x\n## [Contributing](CONTRIBUTING.md)",
                true
            )
            .headings,
            ["pugixml [x", "Contributing"]
        );
        // Every heading is listed, matched or not, fenced lines excluded.
        assert_eq!(
            readme_sections("# T\n## Install\nx", true).headings,
            ["T", "Install"]
        );
        assert_eq!(
            readme_sections(cases[3].0, true).headings,
            ["Contributing", "License"]
        );
    }

    fn links_of(text: &str, path: &str, known: &[&str]) -> Vec<String> {
        let known: HashSet<String> = known.iter().map(|k| (*k).to_owned()).collect();
        let repo: Repo = "o/r".parse().unwrap();
        let mut out: Vec<String> = Vec::new();
        for (raw, written) in raw_links(text) {
            let target = match classify(&raw, written, path, &repo, &known) {
                Some(Link::Repo(p) | Link::Web(p)) => p,
                None => continue,
            };
            if !out.contains(&target) {
                out.push(target);
            }
        }
        out
    }

    #[test]
    fn collects_links() {
        // (text, file it is in, expected targets)
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "See [guide](docs/contributing/README.md) and [site](https://dev.example.com/cla \"t\"), \
                 <https://dev.example.com/cla>, [top](#top), [mail](mailto:a@b.c), https://x.org/a.",
                "CONTRIBUTING.md",
                &["docs/contributing/README.md", "https://dev.example.com/cla", "https://x.org/a"],
            ),
            // Images and badges are not links.
            (
                "![logo](docs/logo.png) [![CI](https://img.shields.io/x.svg)](https://ci.example.com/x) \
                 <img src=\"https://example.com/a\"> https://badgen.net/x",
                "README.md",
                &[],
            ),
            // Parentheses inside a URL.
            (
                "[m](https://en.wikipedia.org/wiki/Magic_number_(programming)) and \
                 (see https://en.wikipedia.org/wiki/Foo_(bar)).",
                "README.md",
                &[
                    "https://en.wikipedia.org/wiki/Magic_number_(programming)",
                    "https://en.wikipedia.org/wiki/Foo_(bar)",
                ],
            ),
            // A URL inside another one is not a second link.
            (
                "https://web.archive.org/web/2020/https://example.com/x",
                "README.md",
                &["https://web.archive.org/web/2020/https://example.com/x"],
            ),
            // Reference definitions; relative targets against the file's folder.
            (
                "Read [the guide][g] and [disclosure](../AI_GUIDELINES.md#22-disclosure).\n\n[g]: ./AI_GUIDELINES.md",
                ".github/PULL_REQUEST_TEMPLATE.md",
                &["AI_GUIDELINES.md", ".github/AI_GUIDELINES.md"],
            ),
            (
                "[x](docs/ai.md) [y](/docs/ai.md?plain=1) <a href=\"HACKING.md\">h</a> \
                 [z](https://github.com/O/R/blob/main/docs/z.md#a)",
                ".github/CONTRIBUTING.md",
                &[".github/docs/ai.md", "docs/ai.md", ".github/HACKING.md", "docs/z.md"],
            ),
            // Backticked repository documentation paths.
            (
                "Read `./AGENT_POLICY.md` and `docs/devel/llm-usage.rst`, run `cargo test`, \
                 see `SubmittingPatches`, `Makefile` and `pyproject.toml`, not `*.md`.\n```\n`docs/x.md`\n```",
                "docs/AGENTS.md",
                &["docs/AGENT_POLICY.md", "docs/devel/llm-usage.rst", "SubmittingPatches"],
            ),
            // Plain-text paths count only when they name a listed file.
            (
                "you MUST read:\n\n* Documentation/process/coding-assistants.rst\n\nand not src/main.rs or a/b.",
                "README",
                &["Documentation/process/coding-assistants.rst"],
            ),
        ];
        let known = [
            "SubmittingPatches",
            "pyproject.toml",
            "Documentation/process/coding-assistants.rst",
        ];
        for (text, path, expected) in cases {
            assert_eq!(links_of(text, path, &known), *expected, "{text}");
        }
    }

    #[test]
    fn cleans_paths() {
        for (path, clean) in [
            ("./X.md", "X.md"),
            ("/docs/a.md", "docs/a.md"),
            ("docs/../AI.md#rules", "AI.md"),
            ("../../a//b/./c.md", "a/b/c.md"),
            ("docs/", "docs"),
        ] {
            assert_eq!(clean_path(path), clean, "{path}");
        }
    }

    // --- policy_files against a fake GitHub that answers by alias and path

    struct Fake {
        listing: Value,
        /// (repository name, path, object)
        files: Vec<(&'static str, String, Value)>,
        queries: RefCell<Vec<String>>,
    }

    impl Api for Fake {
        fn rest_get(&self, _path: &str, _params: &[(&str, String)]) -> Result<Value> {
            bail!("no REST here")
        }
        fn graphql(&self, query: &str, _vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            self.queries.borrow_mut().push(query.to_owned());
            if query.contains("nameWithOwner") {
                return Ok((self.listing.clone(), Vec::new()));
            }
            let mut data = serde_json::Map::new();
            for (k, part) in query
                .split("repository(owner: $owner, name: ")
                .enumerate()
                .skip(1)
            {
                let name = part.split('"').nth(1).unwrap_or_default();
                let path = part
                    .split("\"HEAD:")
                    .nth(1)
                    .and_then(|p| p.split('"').next())
                    .unwrap_or_default();
                let object = self
                    .files
                    .iter()
                    .find(|(n, p, _)| *n == name && p == path)
                    .map_or(Value::Null, |f| f.2.clone());
                data.insert(format!("f{}", k - 1), json!({ "object": object }));
            }
            Ok((Value::Object(data), Vec::new()))
        }
    }

    fn blob(name: &str) -> Value {
        json!({ "name": name, "type": "blob", "mode": 33188 })
    }

    fn symlink(name: &str) -> Value {
        json!({ "name": name, "type": "blob", "mode": 40960 })
    }

    fn folder(name: &str, children: Vec<Value>) -> Value {
        json!({ "name": name, "type": "tree", "mode": 16384, "object": { "entries": children } })
    }

    fn text(text: &str) -> Value {
        json!({ "text": text, "byteSize": text.len(), "isBinary": false })
    }

    fn listing(root: Vec<Value>, github: Vec<Value>, docs: Vec<Value>) -> Value {
        json!({
            "repository": {
                "nameWithOwner": "o/r", "isArchived": false, "pushedAt": "2026-01-01T00:00:00Z",
                "isFork": false, "parent": null,
                "root": { "entries": root }, "github": { "entries": github },
                "docs": { "entries": docs }, "doc": null, "documentation": null,
            },
            "org": null,
        })
    }

    fn fake(listing: Value, files: &[(&str, Value)]) -> Fake {
        Fake {
            listing,
            files: files
                .iter()
                .map(|(path, object)| ("r", (*path).to_owned(), object.clone()))
                .collect(),
            queries: RefCell::new(Vec::new()),
        }
    }

    fn run(api: &Fake, extra: &[&str]) -> Value {
        let extra: Vec<String> = extra.iter().map(|p| (*p).to_owned()).collect();
        policy_files(api, &"o/r".parse().unwrap(), &extra).unwrap()
    }

    fn paths(out: &Value) -> Vec<&str> {
        out["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn symlinks_point_at_their_target() {
        // torvalds/linux: AGENTS.md -> README, whose rule sits under a setext heading.
        let readme = "Linux kernel\n============\n\nAI Coding Assistant\n-------------------\n\nAn LLM MUST read \
                      Documentation/process/coding-assistants.rst.\n\nOther\n-----\nx";
        let api = fake(
            listing(
                vec![
                    blob("README"),
                    symlink("AGENTS.md"),
                    symlink("CLAUDE.md"),
                    blob("GEMINI.md"),
                ],
                vec![symlink("copilot-instructions.md")],
                vec![],
            ),
            &[
                ("README", text(readme)),
                ("AGENTS.md", text("README")),
                ("CLAUDE.md", text("GEMINI.md")),
                ("GEMINI.md", text("Be careful.")),
                (
                    ".github/copilot-instructions.md",
                    text("../docs/agents/rules.md"),
                ),
            ],
        );
        let out = run(&api, &[]);
        let files = out["files"].as_array().unwrap();
        assert_eq!(files[0]["path"], "README");
        assert_eq!(files[0]["section"], "AI Coding Assistant");
        assert!(files[0]["text"].as_str().unwrap().contains("MUST read"));
        assert_eq!(
            files[1],
            json!({ "source": "o/r", "path": "AGENTS.md", "symlink_to": "README" })
        );
        assert_eq!(files[2]["symlink_to"], "GEMINI.md");
        assert_eq!(files[3]["text"], "Be careful.");
        assert_eq!(files[4]["symlink_to"], "docs/agents/rules.md");
        // Only the target that is not in the answer is named as unread.
        assert_eq!(out["not_read"], json!(["docs/agents/rules.md"]));
        assert_eq!(
            out["readme_headings"],
            json!(["Linux kernel", "AI Coding Assistant", "Other"])
        );
    }

    #[test]
    fn symlink_to_a_readme_without_sections_brings_the_whole_readme() {
        let api = fake(
            listing(
                vec![blob("README.md"), symlink("AGENTS.md")],
                vec![],
                vec![],
            ),
            &[
                ("README.md", text("# T\nUse tabs.")),
                ("AGENTS.md", text("README.md")),
            ],
        );
        let out = run(&api, &[]);
        assert_eq!(out["files"][0]["text"], "# T\nUse tabs.");
        assert_eq!(out["files"][0]["section"], Value::Null);
        assert_eq!(out["not_read"], json!([]));
    }

    #[test]
    fn a_readme_that_is_a_symlink_is_reported_as_one() {
        let api = fake(
            listing(vec![symlink("README.md")], vec![], vec![]),
            &[("README.md", text("docs/README.md"))],
        );
        let out = run(&api, &[]);
        assert_eq!(
            out["files"],
            json!([{ "source": "o/r", "path": "README.md", "symlink_to": "docs/README.md" }])
        );
        assert_eq!(out["not_read"], json!(["docs/README.md"]));
    }

    #[test]
    fn identical_files_are_printed_once() {
        let api = fake(
            listing(vec![blob("AGENTS.md"), blob("CLAUDE.md")], vec![], vec![]),
            &[
                ("AGENTS.md", text("same rules")),
                ("CLAUDE.md", text("same rules")),
            ],
        );
        let out = run(&api, &[]);
        assert_eq!(out["files"][0]["text"], "same rules");
        assert_eq!(
            out["files"][1],
            json!({ "source": "o/r", "path": "CLAUDE.md", "same_as": "AGENTS.md" })
        );
    }

    #[test]
    fn reads_template_and_policy_folders_one_level_down() {
        let api = fake(
            listing(
                vec![blob("README.md"), folder("src", vec![blob("AGENTS.md")])],
                vec![
                    folder(
                        "PULL_REQUEST_TEMPLATE",
                        vec![blob("pr.md"), blob("logo.png")],
                    ),
                    folder("workflows", vec![blob("ci.yml")]),
                ],
                vec![
                    folder("contributing", vec![blob("README.md"), blob("testing.md")]),
                    folder("devel", vec![blob("llm-usage.rst"), blob("build.md")]),
                    folder(".agents", vec![blob("AGENTS.md")]),
                    blob("guide.md"),
                ],
            ),
            &[
                (
                    ".github/PULL_REQUEST_TEMPLATE/pr.md",
                    text("- [ ] I did not use AI"),
                ),
                ("docs/contributing/README.md", text("How to contribute")),
                ("docs/devel/llm-usage.rst", text("No LLM output")),
            ],
        );
        let out = run(&api, &[]);
        assert_eq!(
            paths(&out),
            [
                ".github/PULL_REQUEST_TEMPLATE/pr.md",
                "docs/contributing/README.md",
                "docs/devel/llm-usage.rst"
            ]
        );
        assert!(!api.queries.borrow()[1].contains("src/AGENTS.md"));
    }

    #[test]
    fn reads_at_most_twelve_files_and_names_the_rest() {
        let mut docs: Vec<Value> = (0..8)
            .map(|i| blob(&format!("contributing-{i}.md")))
            .collect();
        docs.push(blob("ai-policy.md"));
        let root = vec![blob("CONTRIBUTING.md"), blob("AGENTS.md")];
        let github = vec![folder(
            "PULL_REQUEST_TEMPLATE",
            vec![blob("a.md"), blob("b.md"), blob("c.md"), blob("d.md")],
        )];
        let api = fake(listing(root, github, docs), &[]);
        let out = run(&api, &["docs/contributing-7.md"]);
        let read = api.queries.borrow()[1]
            .matches("object(expression:")
            .count();
        assert_eq!(read, 13, "12 policy files and the --path file");
        let not_read: Vec<&str> = out["not_read"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        // Root first, then AI files, then the rest in listing order; the
        // --path file is read whatever the bound.
        assert_eq!(
            not_read,
            [
                ".github/PULL_REQUEST_TEMPLATE/c.md",
                ".github/PULL_REQUEST_TEMPLATE/d.md",
            ]
        );
        assert!(api.queries.borrow()[1].contains("HEAD:docs/ai-policy.md"));
        // The missing --path file says so; unread policy files do not.
        assert_eq!(
            out["files"],
            json!([{ "source": "o/r", "path": "docs/contributing-7.md", "missing": true }])
        );
    }

    #[test]
    fn reads_at_most_three_files_of_one_folder() {
        let agents: Vec<Value> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|n| blob(&format!("{n}.agent.md")))
            .collect();
        let api = fake(listing(vec![], vec![folder("agents", agents)], vec![]), &[]);
        let out = run(&api, &[]);
        assert_eq!(
            api.queries.borrow()[1]
                .matches("object(expression:")
                .count(),
            3
        );
        assert_eq!(
            out["not_read"],
            json!([".github/agents/d.agent.md", ".github/agents/e.agent.md"])
        );
    }

    #[test]
    fn explicit_paths_are_cleaned_and_typed() {
        let api = fake(
            listing(vec![], vec![], vec![]),
            &[
                ("docs/x.md", text("rules")),
                (
                    "docs",
                    json!({ "entries": [{ "name": "x.md", "type": "blob" }, { "name": "sub", "type": "tree" }] }),
                ),
                (
                    "logo.bin",
                    json!({ "text": null, "byteSize": 9, "isBinary": true }),
                ),
            ],
        );
        let out = run(
            &api,
            &[
                "./docs/x.md#top",
                "/docs/x.md",
                "docs/",
                "logo.bin",
                "gone.md",
            ],
        );
        assert_eq!(
            out["files"],
            json!([
                { "source": "o/r", "path": "docs/x.md", "section": null, "file_bytes": 5, "truncated": false, "text": "rules" },
                { "source": "o/r", "path": "docs", "is_directory": true, "entries": ["x.md", "sub/"] },
                { "source": "o/r", "path": "logo.bin", "binary": true, "file_bytes": 9 },
                { "source": "o/r", "path": "gone.md", "missing": true },
            ])
        );
    }

    #[test]
    fn reports_forks_and_renames() {
        let mut data = listing(vec![], vec![], vec![]);
        data["repository"]["nameWithOwner"] = json!("New/R");
        data["repository"]["isFork"] = json!(true);
        data["repository"]["parent"] = json!({ "nameWithOwner": "Up/R" });
        let out = run(&fake(data, &[]), &[]);
        assert_eq!(out["fork_of"], "up/r");
        assert_eq!(out["moved_to"], "new/r");
        let out = run(&fake(listing(vec![], vec![], vec![]), &[]), &[]);
        assert_eq!(out["fork_of"], Value::Null);
        assert_eq!(out["moved_to"], Value::Null);
    }

    #[test]
    fn a_dot_github_repository_is_listed_once() {
        let mut data = listing(vec![blob("CONTRIBUTING.md")], vec![], vec![]);
        data["repository"]["nameWithOwner"] = json!("o/.github");
        let api = Fake {
            listing: data,
            files: vec![(".github", "CONTRIBUTING.md".to_owned(), text("be kind"))],
            queries: RefCell::new(Vec::new()),
        };
        let out = policy_files(&api, &"o/.github".parse().unwrap(), &[]).unwrap();
        assert!(!api.queries.borrow()[0].contains("org:"));
        assert_eq!(paths(&out), ["CONTRIBUTING.md"]);
        assert!(!out["searched"]
            .as_str()
            .unwrap()
            .contains("o/.github: the same"));
    }

    #[test]
    fn org_files_link_to_github_and_other_docs_are_named() {
        let mut data = listing(
            vec![
                blob("SECURITY.md"),
                blob("BUILDING.md"),
                blob("LICENSE.md"),
                blob("CHANGELOG.md"),
                blob("CODE_OF_CONDUCT.md"),
                blob("MAINTAINERS"),
            ],
            vec![],
            vec![blob("guide.md"), blob("SECURITY.md")],
        );
        data["org"] = json!({ "root": null, "github": { "entries": [blob("CONTRIBUTING.md")] } });
        let api = Fake {
            listing: data,
            files: vec![(
                ".github",
                ".github/CONTRIBUTING.md".to_owned(),
                text("[ai](./AI.md) https://github.com/o/r/blob/main/docs/AI.md"),
            )],
            queries: RefCell::new(Vec::new()),
        };
        let out = run(&api, &[]);
        assert_eq!(out["files"][0]["source"], "o/.github");
        // Relative links stay in `o/.github`; a URL to this repository stays as written.
        assert_eq!(
            out["links"],
            json!([
                "https://github.com/o/.github/blob/HEAD/.github/AI.md",
                "https://github.com/o/r/blob/main/docs/AI.md"
            ])
        );
        assert_eq!(
            out["other_docs"],
            json!([
                "SECURITY.md",
                "CODE_OF_CONDUCT.md",
                "MAINTAINERS",
                "docs/SECURITY.md",
                "BUILDING.md"
            ])
        );
    }

    #[test]
    fn links_are_ordered_and_capped() {
        let many: String = (0..45).map(|i| format!("https://x.org/{i} ")).collect();
        let api = fake(
            listing(
                vec![blob("CONTRIBUTING.md"), blob("AGENTS.md")],
                vec![],
                vec![],
            ),
            &[
                (
                    "CONTRIBUTING.md",
                    text(&format!("{many} [a](AGENTS.md) [d](docs/a.md)")),
                ),
                (
                    "AGENTS.md",
                    text("https://ai.example/policy and [b](docs/b.md)"),
                ),
            ],
        );
        let out = run(&api, &[]);
        let links = out["links"].as_array().unwrap();
        assert_eq!(links.len(), MAX_LINKS);
        assert_eq!(out["links_truncated"], true);
        // AI file first (paths, then URLs), then the rest; never a file already read.
        assert_eq!(links[0], "docs/b.md");
        assert_eq!(links[1], "https://ai.example/policy");
        assert_eq!(links[2], "docs/a.md");
        assert_eq!(links[3], "https://x.org/0");
        assert!(!links.contains(&json!("AGENTS.md")));
    }

    #[test]
    fn readme_without_rules_still_lists_its_headings() {
        let api = fake(
            listing(
                vec![blob("README.cross"), blob("readme.rst")],
                vec![],
                vec![],
            ),
            &[(
                "readme.rst",
                text("Tool\n====\n\nInstall\n-------\npip install"),
            )],
        );
        let out = run(&api, &[]);
        assert_eq!(out["files"], json!([]));
        assert_eq!(out["readme_headings"], json!(["Tool", "Install"]));
        assert_eq!(out["links_truncated"], false);
    }
}
