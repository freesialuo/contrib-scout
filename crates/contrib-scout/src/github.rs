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

/// The `items` of a search answer. Anything else (a GitHub error object, an
/// unexpected shape) is a failed read, not an empty result to cache.
fn search_items<'a>(body: &'a Value, what: &str) -> Result<&'a Vec<Value>> {
    match body["items"].as_array() {
        Some(items) => Ok(items),
        None => {
            let why = body["message"]
                .as_str()
                .unwrap_or("the answer has no `items`");
            bail!("search {what}: unexpected answer from GitHub: {why}")
        }
    }
}

/// `total` and `items`, and `incomplete: true` when GitHub says it gave up
/// on part of the search (its `incomplete_results`).
fn search_result(body: &Value, items: Vec<Value>) -> Value {
    let mut out = json!({ "total": body["total_count"], "items": items });
    if body["incomplete_results"] == json!(true) {
        out["incomplete"] = json!(true);
    }
    out
}

pub fn search_repos(api: &dyn Api, query: &str, limit: u32, sort: Option<&str>) -> Result<Value> {
    let mut params = vec![
        ("q", query.to_owned()),
        ("per_page", limit.clamp(1, 100).to_string()),
    ];
    if let Some(sort) = sort {
        params.push(("sort", sort.to_owned()));
    }
    let body = api.rest_get("search/repositories", &params)?;
    let items: Vec<Value> = search_items(&body, "repos")?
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
        .collect();
    Ok(search_result(&body, items))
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
    let items: Vec<Value> = search_items(&body, "issues")?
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
        .collect();
    Ok(search_result(&body, items))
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

/// File-name stems (lowercase, `-` read as `_`, up to the first `.`) that
/// may state how a project treats contributions and AI-generated ones.
const POLICY_STEMS: &[&str] = &[
    "contributing",
    "ai_policy",
    "llm_policy",
    "ai",
    "ai_usage",
    "ai_contributions",
    "agents",
    "claude",
    "gemini",
    "copilot_instructions",
    "pull_request_template",
];

/// Directories searched for them, in the repository and in the owner's
/// `.github` repository (whose files apply to every repository of the owner).
const POLICY_DIRS: &[(&str, &str)] = &[("root", ""), ("github", ".github"), ("docs", "docs")];

/// Text kept from a README's "Contributing" section.
const README_SECTION_CHARS: usize = 8_000;

/// Outbound links listed per answer.
const MAX_LINKS: usize = 40;

fn stem(name: &str) -> String {
    name.split('.')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
        .replace('-', "_")
}

fn is_policy_file(name: &str) -> bool {
    POLICY_STEMS.contains(&stem(name).as_str())
}

/// The README's first heading that mentions contributing, up to the next
/// heading of the same or a higher level.
fn contributing_section(readme: &str) -> Option<String> {
    let heading_level = |line: &str| {
        let hashes = line.len() - line.trim_start_matches('#').len();
        (hashes > 0 && line[hashes..].starts_with(' ')).then_some(hashes)
    };
    let mut lines = readme.lines();
    let (level, first) = lines.by_ref().find_map(|line| {
        let level = heading_level(line)?;
        line.to_ascii_lowercase()
            .contains("contribut")
            .then_some((level, line))
    })?;
    let mut section = vec![first];
    for line in lines {
        if heading_level(line).is_some_and(|l| l <= level) {
            break;
        }
        section.push(line);
    }
    Some(section.join("\n"))
}

/// Targets of markdown links `[text](target)` and bare `https://` URLs,
/// without anchors, images' duplicates or mail links.
fn links(text: &str, out: &mut Vec<String>) {
    let mut push = |link: &str| {
        let link = link
            .trim()
            .trim_end_matches(['.', ',', ';', '>', '"', '\'']);
        if !link.is_empty()
            && !link.starts_with('#')
            && !link.starts_with("mailto:")
            && !link.contains(char::is_whitespace)
            && !out.iter().any(|l| l == link)
            && out.len() < MAX_LINKS
        {
            out.push(link.to_owned());
        }
    };
    for part in text.split("](").skip(1) {
        if let Some(end) = part.find(')') {
            push(part[..end].split_whitespace().next().unwrap_or(""));
        }
    }
    for part in text.split("https://").skip(1) {
        let end = part
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '<' | '>' | '"' | '`'))
            .unwrap_or(part.len());
        push(&format!("https://{}", &part[..end]));
    }
}

/// The policy files of `repo` and of `{owner}/.github`, the README's
/// "Contributing" section, and any `extra` repository paths, in two
/// requests: one lists the directories, one reads the files.
pub fn policy_files(api: &dyn Api, repo: &Repo, extra: &[String]) -> Result<Value> {
    let tree = |alias: &str, dir: &str| {
        format!(
            "{alias}: object(expression: {}) {{ ... on Tree {{ entries {{ name type }} }} }}",
            serde_json::to_string(&format!("HEAD:{dir}")).unwrap_or_default()
        )
    };
    let trees: String = POLICY_DIRS
        .iter()
        .map(|(alias, dir)| tree(alias, dir))
        .collect::<Vec<_>>()
        .join("\n");
    let query = format!(
        "query($owner: String!, $name: String!) {{
          repository(owner: $owner, name: $name) {{ nameWithOwner isArchived pushedAt {trees} }}
          org: repository(owner: $owner, name: \".github\") {{ {trees} }}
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

    // (source alias, repository name, path, is the README)
    let mut wanted: Vec<(&str, &str, String, bool)> = Vec::new();
    for (source, name) in [("repository", repo.name.as_str()), ("org", ".github")] {
        for (alias, dir) in POLICY_DIRS {
            for entry in data[source][alias]["entries"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let Some(file) = entry["name"].as_str() else {
                    continue;
                };
                let readme = source == "repository" && dir.is_empty() && stem(file) == "readme";
                if entry["type"] == "blob" && (is_policy_file(file) || readme) {
                    let path = if dir.is_empty() {
                        file.to_owned()
                    } else {
                        format!("{dir}/{file}")
                    };
                    wanted.push((source, name, path, readme));
                }
            }
        }
    }
    for path in extra {
        let path = path.trim_matches('/').to_owned();
        match wanted
            .iter_mut()
            .find(|(s, _, p, _)| *s == "repository" && *p == path)
        {
            // Asked for by name: the whole file, not just its Contributing section.
            Some(entry) => entry.3 = false,
            None => wanted.push(("repository", repo.name.as_str(), path, false)),
        }
    }

    let mut files = Vec::new();
    let mut outbound = Vec::new();
    if !wanted.is_empty() {
        let blobs: Vec<String> = wanted
            .iter()
            .enumerate()
            .map(|(i, (_, name, path, _))| {
                format!(
                    "f{i}: repository(owner: $owner, name: {}) {{ object(expression: {}) {{ ... on Blob {{ text byteSize isBinary }} }} }}",
                    serde_json::to_string(name).unwrap_or_default(),
                    serde_json::to_string(&format!("HEAD:{path}")).unwrap_or_default(),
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
        for (i, (source, name, path, readme)) in wanted.iter().enumerate() {
            let blob = &blob_data[format!("f{i}")]["object"];
            let source = if *source == "org" {
                format!("{}/{name}", repo.owner)
            } else {
                repo.key()
            };
            if blob.is_null() {
                if extra.iter().any(|p| p.trim_matches('/') == path) {
                    files.push(json!({ "source": source, "path": path, "missing": true }));
                }
                continue;
            }
            if blob["isBinary"] == json!(true) {
                continue;
            }
            let full = blob["text"].as_str().unwrap_or_default();
            let (text, truncated) = if *readme {
                let Some(section) = contributing_section(full) else {
                    continue;
                };
                truncate(&section, README_SECTION_CHARS)
            } else {
                truncate(full, POLICY_TEXT_CHARS)
            };
            links(&text, &mut outbound);
            files.push(json!({
                "source": source,
                "path": path,
                "section": if *readme { json!("contributing") } else { Value::Null },
                "file_bytes": blob["byteSize"],
                "truncated": truncated,
                "text": text,
            }));
        }
    }
    let searched = format!(
        "{0}: /, .github/, docs/; {1}/.github: /, .github/, docs/; README contributing section",
        repo.key(),
        repo.owner
    );
    Ok(json!({
        "archived": data["repository"]["isArchived"],
        "pushed_at": data["repository"]["pushedAt"],
        "searched": searched,
        "files": files,
        "links": outbound,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_policy_names() {
        for name in [
            "CONTRIBUTING.md",
            "contributing.rst",
            "AI-POLICY.md",
            "AGENTS.md",
            "pull_request_template.md",
            "copilot-instructions.md",
            "CONTRIBUTING",
        ] {
            assert!(is_policy_file(name), "{name}");
        }
        for name in ["README.md", "LICENSE", "Cargo.toml", "ai_policy_old_notes"] {
            assert!(!is_policy_file(name), "{name}");
        }
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate("héllo", 2), ("hé…".to_owned(), true));
        assert_eq!(truncate("hi", 2), ("hi".to_owned(), false));
    }

    #[test]
    fn finds_readme_contributing_section() {
        let readme = "# Tool\nintro\n## Install\nx\n## Contributing\nPRs welcome!\n### Setup\nrun it\n## License\nMIT\n";
        assert_eq!(
            contributing_section(readme).unwrap(),
            "## Contributing\nPRs welcome!\n### Setup\nrun it"
        );
        assert!(contributing_section("# Tool\n#hashtag contributing\n").is_none());
    }

    #[test]
    fn collects_links() {
        let mut out = Vec::new();
        links(
            "See [guide](docs/contributing/README.md) and [site](https://dev.example.com/cla \"t\"), \
             <https://dev.example.com/cla>, [top](#top), https://x.org/a.",
            &mut out,
        );
        assert_eq!(
            out,
            [
                "docs/contributing/README.md",
                "https://dev.example.com/cla",
                "https://x.org/a"
            ]
        );
    }
}
