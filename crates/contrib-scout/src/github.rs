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
pub const POLICY_TEXT_CHARS: usize = 30_000;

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
    closedByPullRequestsReferences(first: 5, includeClosedPrs: false) {
      nodes { number url state isDraft author { login } }
    }";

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
                comments(last: 100) {{ totalCount nodes {{ author {{ login }} createdAt body }} }}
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
    let comments: Vec<Value> = issue["comments"]["nodes"]
        .as_array()
        .map(|nodes| {
            nodes
                .iter()
                .map(|c| json!({ "author": c["author"]["login"], "created_at": c["createdAt"], "body": c["body"] }))
                .collect()
        })
        .unwrap_or_default();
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

fn is_policy_file(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
        .replace('-', "_");
    POLICY_STEMS.contains(&stem.as_str())
}

/// The policy files of `repo` (and of `{owner}/.github`), in two requests:
/// one lists the directories, one reads the matching files.
pub fn policy_files(api: &dyn Api, repo: &Repo) -> Result<Value> {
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
          repository(owner: $owner, name: $name) {{ nameWithOwner isArchived {trees} }}
          org: repository(owner: $owner, name: \".github\") {{ {trees} }}
        }}"
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name });
    let (data, errors) = api.graphql(&query, &variables)?;
    not_found(&data, &errors, repo)?;

    // (source alias, repository name, path)
    let mut found: Vec<(&str, &str, String)> = Vec::new();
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
                if entry["type"] == "blob" && is_policy_file(file) {
                    let path = if dir.is_empty() {
                        file.to_owned()
                    } else {
                        format!("{dir}/{file}")
                    };
                    found.push((source, name, path));
                }
            }
        }
    }

    let mut files = Vec::new();
    if !found.is_empty() {
        let blobs: Vec<String> = found
            .iter()
            .enumerate()
            .map(|(i, (_, name, path))| {
                format!(
                    "f{i}: repository(owner: $owner, name: {}) {{ object(expression: {}) {{ ... on Blob {{ text byteSize isBinary }} }} }}",
                    serde_json::to_string(name).unwrap_or_default(),
                    serde_json::to_string(&format!("HEAD:{path}")).unwrap_or_default(),
                )
            })
            .collect();
        let query = format!("query($owner: String!) {{ {} }}", blobs.join("\n"));
        let (data, _) = api.graphql(&query, &json!({ "owner": repo.owner }))?;
        for (i, (source, name, path)) in found.iter().enumerate() {
            let blob = &data[format!("f{i}")]["object"];
            if blob.is_null() || blob["isBinary"] == json!(true) {
                continue;
            }
            let (text, truncated) =
                truncate(blob["text"].as_str().unwrap_or_default(), POLICY_TEXT_CHARS);
            files.push(json!({
                "source": if *source == "org" { format!("{}/{name}", repo.owner) } else { repo.key() },
                "path": path,
                "bytes": blob["byteSize"],
                "truncated": truncated,
                "text": text,
            }));
        }
    }
    Ok(json!({ "archived": data["repository"]["isArchived"], "files": files }))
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
}
