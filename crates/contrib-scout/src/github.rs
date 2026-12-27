//! GitHub reads and their normalized JSON, including optional PR evidence.

pub(crate) mod activity;
pub(crate) mod counts;
pub(crate) mod history;
pub(crate) mod opinions;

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

/// Assignees and linked pull requests shown per issue; beyond this, the
/// answer carries GitHub's total.
const SHOWN: usize = 10;

/// What is read of a pull request that links to or mentions an issue.
const PR_FIELDS: &str =
    "number title url state isDraft author { login } repository { nameWithOwner }";

/// What is read of a comment's author to tell people from bots.
const COMMENT_AUTHOR: &str = "author { login __typename } authorAssociation createdAt";

/// Fields read for every issue, in the list and alone.
fn issue_fields() -> String {
    format!(
        "number title url createdAt updatedAt
        author {{ login }} authorAssociation
        labels(first: 20) {{ nodes {{ name }} }}
        assignees(first: {SHOWN}) {{ totalCount nodes {{ login }} }}
        comments {{ totalCount }}
        closedByPullRequestsReferences(first: {SHOWN}, includeClosedPrs: false) {{
          totalCount nodes {{ {PR_FIELDS} }}
        }}"
    )
}

/// Bot comments get their body cut to this length in `issue`.
const BOT_COMMENT_CHARS: usize = 600;

/// Author associations of people who speak for the project.
const MAINTAINER_ASSOCIATIONS: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];

/// Whether an author (`{ login, __typename }`) is an automaton: a GitHub App
/// (`__typename: Bot`, `name[bot]`), or an ordinary account named like one,
/// as many projects run them: `k8s-ci-robot`, `llvmbot`, `rust-rfcbot`,
/// `openshift-merge-robot`, `foo-bot-bar`. The rule is the lowercased login
/// ending in `bot` (so `robot` too) or containing `-bot-`; a person named
/// e.g. `talbot` reads as a bot, while `abbott`, `robothy` and
/// `talbot-smith` read as people.
fn is_bot_author(author: &Value) -> bool {
    let login = author["login"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    author["__typename"] == "Bot"
        || login.ends_with("[bot]")
        || login.ends_with("bot")
        || login.contains("-bot-")
}

fn is_bot(comment: &Value) -> bool {
    is_bot_author(&comment["author"])
}

fn is_maintainer(comment: &Value) -> bool {
    comment["authorAssociation"]
        .as_str()
        .is_some_and(|a| MAINTAINER_ASSOCIATIONS.contains(&a))
}

/// From comments (oldest first): the latest one by a human, and whether a
/// maintainer other than the issue's own `author` is among their authors (a
/// maintainer adding to an issue they filed has not answered anyone). Bots'
/// comments (automatic analyses, CI reports, reposts) and deleted accounts
/// (no author) say nothing about whether anyone is on it.
fn human_activity(comments: &Value, author: &Value) -> (Value, bool) {
    let humans: Vec<&Value> = comments
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| !c["author"].is_null() && !is_bot(c))
        .collect();
    let last = humans.last().map_or(Value::Null, |c| {
        json!({ "author": c["author"]["login"], "association": c["authorAssociation"], "at": c["createdAt"] })
    });
    let replied = humans
        .iter()
        .any(|c| is_maintainer(c) && c["author"]["login"] != author["login"]);
    (last, replied)
}

/// A pull request in an issue summary or detail. Its `repo` is
/// its own repository, which may be a fork or another project.
fn pr_entry(pr: &Value) -> Value {
    json!({
        "number": pr["number"], "title": pr["title"], "url": pr["url"], "state": pr["state"],
        "draft": pr["isDraft"], "author": pr["author"]["login"],
        "repo": pr["repository"]["nameWithOwner"].as_str().map(str::to_ascii_lowercase),
    })
}

/// The canonical name (GitHub's `nameWithOwner`) when GitHub answered for a
/// renamed or moved repository.
fn moved_to(name_with_owner: &Value, repo: &Repo) -> Option<String> {
    let canonical = name_with_owner.as_str()?.to_ascii_lowercase();
    (canonical != repo.key()).then_some(canonical)
}

/// What both `issues` items and `issue` say about an issue. Assignees and
/// linked pull requests come with GitHub's total when more exist than shown.
fn issue_summary(issue: &Value) -> Value {
    let linked: Vec<Value> = issue["closedByPullRequestsReferences"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(pr_entry)
        .collect();
    let mut out = json!({
        "number": issue["number"],
        "title": issue["title"],
        "url": issue["url"],
        "author": issue["author"]["login"],
        "author_association": issue["authorAssociation"],
        "created_at": issue["createdAt"],
        "updated_at": issue["updatedAt"],
        "labels": names(&issue["labels"]["nodes"], "name"),
        "assignees": logins(&issue["assignees"]["nodes"]),
        "linked_prs": linked,
    });
    for (field, connection) in [
        ("assignees_total", "assignees"),
        ("linked_prs_total", "closedByPullRequestsReferences"),
    ] {
        let shown = issue[connection]["nodes"].as_array().map_or(0, Vec::len);
        if let Some(total) = issue[connection]["totalCount"].as_u64() {
            if total > shown as u64 {
                out[field] = json!(total);
            }
        }
    }
    out
}

fn not_found(data: &Value, errors: &[crate::gh::GraphqlError], repo: &Repo) -> Result<()> {
    if data["repository"].is_null() {
        let why = errors.first().map_or("not found", |e| e.message.as_str());
        bail!("{repo}: {why}");
    }
    Ok(())
}

/// Errors beside data mean part of the answer is missing (a timeout on one
/// node, a rate limit): caching it would pass a part off as the whole.
fn partial(errors: &[crate::gh::GraphqlError], what: &str) -> Result<()> {
    if !errors.is_empty() {
        let messages: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
        bail!("{what}: GitHub answered in part: {}", messages.join("; "));
    }
    Ok(())
}

/// Up to [`MAX_ISSUES`] open issues, most recently updated first; `capped`
/// when the repository has more.
pub fn list_issues(api: &dyn Api, repo: &Repo) -> Result<Value> {
    let query = format!(
        "query($owner: String!, $name: String!, $after: String) {{
          repository(owner: $owner, name: $name) {{
            nameWithOwner isArchived hasIssuesEnabled
            issues(states: OPEN, first: 100, after: $after, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{
              totalCount
              pageInfo {{ hasNextPage endCursor }}
              nodes {{
                {fields}
                recentComments: comments(last: {SHOWN}) {{ nodes {{ {COMMENT_AUTHOR} }} }}
                bodyText
              }}
            }}
          }}
        }}",
        fields = issue_fields()
    );
    let mut issues = Vec::new();
    // An issue updated while paging moves up and shows on two pages.
    let mut seen = std::collections::HashSet::new();
    let mut after = Value::Null;
    let mut head = None; // the repository as the first page saw it
    loop {
        let variables = json!({ "owner": repo.owner, "name": repo.name, "after": after });
        let (data, errors) = api.graphql(&query, &variables)?;
        not_found(&data, &errors, repo)?;
        partial(&errors, &repo.to_string())?;
        let repository = &data["repository"];
        let connection = &repository["issues"];
        head.get_or_insert_with(|| {
            json!({
                "name": repository["nameWithOwner"],
                "archived": repository["isArchived"],
                "issues_enabled": repository["hasIssuesEnabled"],
                "total": connection["totalCount"],
            })
        });
        // Ten pages take most of a minute: say so once, on stderr.
        let total = connection["totalCount"].as_u64().unwrap_or(0);
        if after.is_null() && total > 300 {
            eprintln!("contrib-scout: {repo} has {total} open issues; reading them takes up to a minute once, then every agent gets them from the cache");
        }
        let nodes = connection["nodes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for issue in nodes {
            if !seen.insert(issue["number"].as_u64()) {
                continue;
            }
            let (excerpt, _) = truncate(
                issue["bodyText"].as_str().unwrap_or_default().trim(),
                EXCERPT_CHARS,
            );
            let (last_human, maintainer_replied) =
                human_activity(&issue["recentComments"]["nodes"], &issue["author"]);
            let mut item = issue_summary(issue);
            item["comments"] = issue["comments"]["totalCount"].clone();
            item["last_human_comment"] = last_human;
            item["maintainer_replied"] = json!(maintainer_replied);
            item["excerpt"] = json!(excerpt);
            issues.push(item);
        }
        let page = &connection["pageInfo"];
        let next = &page["endCursor"];
        // An empty page or a cursor that does not move would page forever.
        if issues.len() >= MAX_ISSUES
            || page["hasNextPage"] != json!(true)
            || nodes.is_empty()
            || next.is_null()
            || *next == after
        {
            break;
        }
        after = next.clone();
    }
    issues.truncate(MAX_ISSUES);
    let head = head.unwrap_or_default();
    let listed = issues.len() as u64;
    let mut out = json!({
        "archived": head["archived"],
        "issues_enabled": head["issues_enabled"],
        "open_issues": head["total"],
        "capped": head["total"].as_u64().is_some_and(|total| total > listed),
        "order": "updated_at desc",
        "issues": issues,
    });
    if let Some(moved) = moved_to(&head["name"], repo) {
        out["moved_to"] = json!(moved);
    }
    Ok(out)
}

/// Use GitHub's rendered anchors: it resolves shorthand in the PR's own
/// repository and leaves code spans, comments and escaped examples unlinked.
fn links_to_issue(html: &Value, issue_url: &str) -> bool {
    let Some(html) = html.as_str() else {
        return false;
    };
    html.split("<a ")
        .skip(1)
        .filter_map(|anchor| anchor.split_once('>'))
        .flat_map(|(attributes, _)| attributes.split_ascii_whitespace())
        .filter_map(|attr| attr.strip_prefix("href=\""))
        .filter_map(|href| href.split_once('"'))
        .any(|(url, _)| {
            let target = url.split(['?', '#']).next().unwrap_or_default();
            !issue_url.is_empty() && target.trim_end_matches('/').eq_ignore_ascii_case(issue_url)
        })
}

/// A timeline event can come from a comment or an earlier edit. Only a
/// current link in the PR itself corroborates a non-closing mention. Keep
/// the other events inspectable, including ones made by bots.
fn pr_references(issue: &Value, out: &mut Value) {
    let mut seen = HashSet::new();
    let mut linked = Vec::new();
    let mut mentioned = Vec::new();
    let mut closed = Vec::new();
    let mut merged = Vec::new();
    let mut weak = Vec::new();
    let issue_url = issue["url"].as_str().unwrap_or_default();
    // The open-only list keeps active links visible even if older attempts
    // fill allLinks. Prefer both kinds of explicit link over timeline events.
    let links = ["closedByPullRequestsReferences", "allLinks"]
        .into_iter()
        .flat_map(|field| issue[field]["nodes"].as_array().into_iter().flatten())
        .map(|pr| (pr, None));
    let events = issue["mentions"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|event| event["source"]["__typename"] == "PullRequest")
        .map(|event| (&event["source"], Some(event)));
    for (pr, event) in links.chain(events) {
        let Some(url) = pr["url"].as_str() else {
            continue;
        };
        if !seen.insert(url.to_ascii_lowercase()) {
            continue;
        }
        let mut entry = pr_entry(pr);
        if let Some(event) = event {
            entry["event_url"] = event["url"].clone();
            entry["referenced_by"] = event["actor"]["login"].clone();
            if links_to_issue(&pr["bodyHTML"], issue_url) {
                entry["evidence"] = json!("body");
            } else if links_to_issue(&pr["titleHTML"], issue_url) {
                entry["evidence"] = json!("title");
            } else {
                entry["evidence"] = json!("timeline");
                weak.push(entry);
                continue;
            }
        } else if pr["state"] == "OPEN" {
            linked.push(entry);
            continue;
        } else {
            entry["evidence"] = json!("linked");
        }
        match pr["state"].as_str() {
            Some("OPEN") => mentioned.push(entry),
            Some("CLOSED") => closed.push(entry),
            Some("MERGED") => merged.push(entry),
            _ => weak.push(entry),
        }
    }
    let linked_count = linked.len() as u64;
    if out["linked_prs_total"]
        .as_u64()
        .is_some_and(|n| n <= linked_count)
    {
        out.as_object_mut()
            .expect("issue summary")
            .remove("linked_prs_total");
    }
    out["linked_prs"] = json!(linked);
    out["mentioned_in_prs"] = json!(mentioned);
    out["closed_unmerged_prs"] = json!(closed);
    out["merged_prs"] = json!(merged);
    out["cross_referenced_prs"] = json!(weak);
    out["pr_references_truncated"] = json!(
        issue["mentions"]["pageInfo"]["hasPreviousPage"] == true
            || issue["allLinks"]["pageInfo"]["hasNextPage"] == true
            || out.get("linked_prs_total").is_some()
    );
}

/// One issue with its body, the last 100 comments and PR references by state.
pub fn issue(api: &dyn Api, repo: &Repo, number: u64) -> Result<Value> {
    let query = format!(
        "query($owner: String!, $name: String!, $number: Int!) {{
          repository(owner: $owner, name: $name) {{
            nameWithOwner isArchived
            issueOrPullRequest(number: $number) {{
              __typename
              ... on Issue {{
                {fields} state stateReason body locked
                thread: comments(last: 100) {{ nodes {{ {COMMENT_AUTHOR} url body }} }}
                allLinks: closedByPullRequestsReferences(first: 100, includeClosedPrs: true) {{
                  pageInfo {{ hasNextPage }}
                  nodes {{ {PR_FIELDS} }}
                }}
                mentions: timelineItems(itemTypes: [CROSS_REFERENCED_EVENT], last: 100) {{
                  pageInfo {{ hasPreviousPage }}
                  nodes {{ ... on CrossReferencedEvent {{
                    url actor {{ login }}
                    source {{ __typename ... on PullRequest {{ {PR_FIELDS} bodyHTML titleHTML }} }}
                  }} }}
                }}
              }}
              ... on PullRequest {{ number title url state }}
            }}
          }}
        }}",
        fields = issue_fields()
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name, "number": number });
    let (data, errors) = api.graphql(&query, &variables)?;
    not_found(&data, &errors, repo)?;
    let issue = &data["repository"]["issueOrPullRequest"];
    // A missing number is a null issue with a NOT_FOUND error; any other
    // error means part of the answer is missing.
    if issue.is_null()
        && errors
            .iter()
            .all(|e| e.kind.as_deref() == Some("NOT_FOUND"))
    {
        bail!("{repo}#{number}: no such issue");
    }
    partial(&errors, &format!("{repo}#{number}"))?;
    if issue["__typename"] == "PullRequest" {
        bail!(
            "{repo}#{number} is a pull request, not an issue ({})",
            issue["url"]
        );
    }
    let thread = &issue["thread"]["nodes"];
    let comments: Vec<Value> = thread
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let bot = is_bot(c);
            let body = c["body"].as_str().unwrap_or_default();
            let body = if bot {
                truncate(body, BOT_COMMENT_CHARS).0
            } else {
                body.to_owned()
            };
            let mut comment = json!({
                "author": c["author"]["login"],
                "association": c["authorAssociation"],
                "bot": bot,
                "url": c["url"],
                "created_at": c["createdAt"],
                "body": body,
            });
            // Preserve the base thread even when an unexpected response shape
            // would otherwise turn missing evidence into an empty statement.
            let present = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
            if !c["body"].is_string()
                || !present(&c["url"])
                || !present(&c["createdAt"])
                || !present(&c["authorAssociation"])
                || c.get("author").is_none()
                || (!c["author"].is_null()
                    && (!present(&c["author"]["login"]) || !present(&c["author"]["__typename"])))
            {
                comment["source_incomplete"] = json!(true);
            }
            comment
        })
        .collect();
    let (last_human, maintainer_replied) = human_activity(thread, &issue["author"]);
    let mut out = issue_summary(issue);
    pr_references(issue, &mut out);
    let total = issue["comments"]["totalCount"].as_u64().unwrap_or_default();
    out["state"] = issue["state"].clone();
    out["state_reason"] = issue["stateReason"].clone();
    out["archived"] = data["repository"]["isArchived"].clone();
    out["locked"] = issue["locked"].clone();
    out["body"] = issue["body"].clone();
    out["comments_total"] = issue["comments"]["totalCount"].clone();
    out["comments_omitted"] = json!(total.saturating_sub(comments.len() as u64));
    out["last_human_comment"] = last_human;
    out["maintainer_replied"] = json!(maintainer_replied);
    if comments.iter().any(|c| c["source_incomplete"] == true)
        || issue["comments"]["totalCount"].as_u64().is_none()
        || total.min(100) != comments.len() as u64
    {
        out["comment_evidence_incomplete"] = json!(true);
    }
    out["comments"] = json!(comments);
    if let Some(moved) = moved_to(&data["repository"]["nameWithOwner"], repo) {
        out["moved_to"] = json!(moved);
    }
    Ok(out)
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    #[test]
    fn a_reporter_adding_to_their_own_issue_has_not_replied() {
        let comment = |login: &str, association: &str| {
            json!({ "author": { "login": login, "__typename": "User" },
                    "authorAssociation": association, "createdAt": "2026-01-01T00:00:00Z" })
        };
        let reporter = json!({ "login": "maint" });
        let own = json!([comment("maint", "COLLABORATOR")]);
        let (last, replied) = human_activity(&own, &reporter);
        assert_eq!(last["author"], "maint");
        assert!(!replied);
        let answered = json!([comment("maint", "COLLABORATOR"), comment("other", "MEMBER")]);
        assert!(human_activity(&answered, &reporter).1);
        assert!(human_activity(&own, &json!({ "login": "user" })).1);
    }
}

#[cfg(test)]
mod issue_tests {
    use super::*;
    use crate::gh::{split_graphql, GraphqlError};
    use anyhow::anyhow;
    use std::cell::RefCell;

    /// GitHub as canned answers, one per call in order: a REST body, or a
    /// GraphQL body split as `gh` would; `Err` fails the call itself.
    struct Fake(RefCell<Vec<Result<Value>>>);

    impl Fake {
        fn new(answers: impl IntoIterator<Item = Value>) -> Self {
            Self(RefCell::new(answers.into_iter().map(Ok).collect()))
        }
        fn next(&self) -> Result<Value> {
            let mut answers = self.0.borrow_mut();
            assert!(!answers.is_empty(), "called once too often");
            answers.remove(0)
        }
        fn left(&self) -> usize {
            self.0.borrow().len()
        }
    }

    impl Api for Fake {
        fn rest_get(&self, _path: &str, _params: &[(&str, String)]) -> Result<Value> {
            self.next()
        }
        fn graphql(&self, _query: &str, _vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            split_graphql(self.next()?)
        }
    }

    fn repo() -> Repo {
        "o/r".parse().unwrap()
    }

    fn comment(login: &str, association: &str) -> Value {
        let typename = if login.ends_with("[bot]") {
            "Bot"
        } else {
            "User"
        };
        json!({
            "author": {"login": login, "__typename": typename},
            "authorAssociation": association,
            "createdAt": "2024-01-01T00:00:00Z", "body": "text",
        })
    }

    fn pr(number: u64, repo: &str, state: &str) -> Value {
        json!({
            "__typename": "PullRequest",
            "number": number, "url": format!("https://github.com/{repo}/pull/{number}"),
            "state": state, "isDraft": false, "author": {"login": "dev"},
            "repository": {"nameWithOwner": repo},
        })
    }

    fn node(number: u64) -> Value {
        json!({
            "number": number, "title": format!("issue {number}"), "url": "u",
            "createdAt": "2024-01-01T00:00:00Z", "updatedAt": "2024-01-02T00:00:00Z",
            "author": {"login": "filer"}, "authorAssociation": "MEMBER",
            "labels": {"nodes": []},
            "assignees": {"totalCount": 0, "nodes": []},
            "comments": {"totalCount": 0},
            "closedByPullRequestsReferences": {"totalCount": 0, "nodes": []},
            "recentComments": {"nodes": []},
            "bodyText": "body",
        })
    }

    fn page(nodes: Vec<Value>, total: u64, next: Option<&str>) -> Value {
        json!({"data": {"repository": {
            "nameWithOwner": "o/r", "isArchived": false, "hasIssuesEnabled": true,
            "issues": {
                "totalCount": total,
                "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
                "nodes": nodes,
            },
        }}})
    }

    /// A single issue with `comments` as its whole thread.
    fn single(comments: Vec<Value>) -> Value {
        let mut issue = node(7);
        issue["__typename"] = json!("Issue");
        issue["state"] = json!("OPEN");
        issue["body"] = json!("body");
        issue["locked"] = json!(false);
        issue["comments"]["totalCount"] = json!(comments.len());
        issue["thread"] = json!({ "nodes": comments });
        issue["url"] = json!("https://github.com/O/R/issues/7");
        issue["mentions"] = json!({ "nodes": [], "pageInfo": {"hasPreviousPage":false} });
        issue["allLinks"] = json!({ "nodes": [], "pageInfo": {"hasNextPage":false} });
        json!({"data": {"repository": {
            "nameWithOwner": "o/r", "isArchived": false, "issueOrPullRequest": issue,
        }}})
    }

    fn timeout() -> Value {
        json!([{"type": "TIMEOUT", "path": ["repository"], "message": "Timeout on validation"}])
    }

    #[test]
    fn partial_answers_fail() {
        let mut first = page(vec![node(1)], 5, None);
        first["errors"] = timeout();
        let error = list_issues(&Fake::new([first]), &repo()).unwrap_err();
        assert!(
            error.to_string().contains("Timeout on validation"),
            "{error}"
        );

        // A failed later page fails the list: no first page passed off as all.
        let api = Fake::new([page(vec![node(1)], 5, Some("c1"))]);
        api.0
            .borrow_mut()
            .push(Err(anyhow!("gh api graphql: HTTP 502")));
        let error = list_issues(&api, &repo()).unwrap_err();
        assert!(error.to_string().contains("502"), "{error}");

        let mut answer = single(vec![]);
        answer["data"]["repository"]["issueOrPullRequest"] = Value::Null;
        answer["errors"] = timeout();
        let error = issue(&Fake::new([answer]), &repo(), 7).unwrap_err();
        assert!(
            error.to_string().contains("Timeout on validation"),
            "{error}"
        );
        assert!(!error.to_string().contains("no such issue"), "{error}");

        // A genuine missing number is still "no such issue".
        let mut answer = single(vec![]);
        answer["data"]["repository"]["issueOrPullRequest"] = Value::Null;
        answer["errors"] = json!([{"type": "NOT_FOUND", "path": ["repository", "issueOrPullRequest"],
            "message": "Could not resolve to an issue or pull request with the number of 7."}]);
        let error = issue(&Fake::new([answer]), &repo(), 7).unwrap_err();
        assert!(error.to_string().contains("no such issue"), "{error}");
    }

    #[test]
    fn search_wrong_shapes_fail() {
        for body in [
            json!({"foo": 1}),
            json!({"message": "API rate limit exceeded"}),
            json!([]),
        ] {
            let api = Fake::new([body.clone(), body]);
            assert!(search_repos(&api, "q", 10, None).is_err());
            assert!(search_issues(&api, "q", 10, None).is_err());
        }
        let api = Fake::new([json!({"message": "API rate limit exceeded"})]);
        let error = search_repos(&api, "q", 10, None).unwrap_err();
        assert!(error.to_string().contains("rate limit"), "{error}");
    }

    #[test]
    fn search_passes_incomplete() {
        let api = Fake::new([
            json!({"total_count": 1, "incomplete_results": true, "items": [{"full_name": "o/r"}]}),
            json!({"total_count": 0, "incomplete_results": false, "items": []}),
        ]);
        let out = search_repos(&api, "q", 10, None).unwrap();
        assert_eq!(out["incomplete"], true);
        assert_eq!(out["items"][0]["repo"], "o/r");
        let out = search_issues(&api, "q", 10, None).unwrap();
        assert_eq!(out.get("incomplete"), None);
        assert_eq!(out["items"], json!([]));
    }

    #[test]
    fn pages_dedupe_and_stop() {
        // #2 was updated while paging and shows on both pages.
        let api = Fake::new([
            page(vec![node(1), node(2)], 3, Some("c1")),
            page(vec![node(2), node(3)], 3, None),
        ]);
        let out = list_issues(&api, &repo()).unwrap();
        let numbers: Vec<&Value> = out["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| &i["number"])
            .collect();
        assert_eq!(numbers, [1, 2, 3]);
        assert_eq!(out["capped"], false);

        // hasNextPage with an empty page, or a cursor that does not move:
        // stop instead of asking forever (a third call would panic).
        let api = Fake::new([
            page(vec![node(1)], 9, Some("c1")),
            page(vec![], 9, Some("c2")),
        ]);
        assert!(list_issues(&api, &repo()).is_ok());
        assert_eq!(api.left(), 0);
        let api = Fake::new([
            page(vec![node(1)], 9, Some("c1")),
            page(vec![node(2)], 9, Some("c1")),
        ]);
        assert_eq!(
            list_issues(&api, &repo()).unwrap()["issues"][1]["number"],
            2
        );
    }

    #[test]
    fn says_when_capped_or_disabled_or_moved() {
        let out = list_issues(&Fake::new([page(vec![node(1)], 1933, None)]), &repo()).unwrap();
        assert_eq!(out["capped"], true);
        assert_eq!(out["order"], "updated_at desc");
        assert_eq!(out["open_issues"], 1933);
        assert_eq!(out["issues_enabled"], true);
        assert_eq!(out.get("moved_to"), None);

        let mut disabled = page(vec![], 0, None);
        disabled["data"]["repository"]["hasIssuesEnabled"] = json!(false);
        // GitHub answers with the canonical spelling; only another name is a move.
        disabled["data"]["repository"]["nameWithOwner"] = json!("O/R");
        let out = list_issues(&Fake::new([disabled]), &repo()).unwrap();
        assert_eq!(out["issues_enabled"], false);
        assert_eq!(out["capped"], false);
        assert_eq!(out.get("moved_to"), None);

        let mut moved = page(vec![], 0, None);
        moved["data"]["repository"]["nameWithOwner"] = json!("New-Owner/R");
        let out = list_issues(&Fake::new([moved]), &repo()).unwrap();
        assert_eq!(out["moved_to"], "new-owner/r");
        let mut moved = single(vec![]);
        moved["data"]["repository"]["nameWithOwner"] = json!("o/renamed");
        let out = issue(&Fake::new([moved]), &repo(), 7).unwrap();
        assert_eq!(out["moved_to"], "o/renamed");
    }

    #[test]
    fn tells_bots_from_people() {
        let author = |login: &str, typename: &str| json!({"login": login, "__typename": typename});
        for login in [
            "k8s-triage-robot",
            "k8s-ci-robot",
            "llvmbot",
            "rustbot",
            "rust-rfcbot",
            "openshift-bot",
            "openshift-merge-robot",
            "LLVMBot",
            "dependabot[bot]",
            "ci-bot-account",
            // A person named like a bot: a known, accepted miss.
            "talbot",
        ] {
            assert!(is_bot_author(&author(login, "User")), "{login}");
        }
        assert!(is_bot_author(&author("copilot", "Bot")));
        for login in ["abbott", "robothy", "talbot-smith", "bottle", "octocat"] {
            assert!(!is_bot_author(&author(login, "User")), "{login}");
        }
        assert!(!is_bot_author(&Value::Null), "a deleted account");
    }

    #[test]
    fn maintainer_reply_counts_the_whole_thread() {
        let mut thread = vec![comment("lead", "MEMBER")];
        thread.extend((0..6).map(|_| comment("k8s-triage-robot", "NONE")));
        let out = issue(&Fake::new([single(thread.clone())]), &repo(), 7).unwrap();
        assert_eq!(out["maintainer_replied"], true);
        assert_eq!(out["last_human_comment"]["author"], "lead");
        assert_eq!(out["comments"][1]["bot"], true);

        // The list reads the same rule from its recent-comments window.
        let mut item = node(1);
        item["recentComments"]["nodes"] = json!(thread);
        let out = list_issues(&Fake::new([page(vec![item], 1, None)]), &repo()).unwrap();
        assert_eq!(out["issues"][0]["maintainer_replied"], true);
        assert_eq!(out["issues"][0]["author_association"], "MEMBER");

        // A bot with a MEMBER badge, or a deleted account, is no reply.
        let mut ghost = comment("x", "MEMBER");
        ghost["author"] = Value::Null;
        let thread = vec![comment("llvmbot", "MEMBER"), ghost];
        let out = issue(&Fake::new([single(thread)]), &repo(), 7).unwrap();
        assert_eq!(out["maintainer_replied"], false);
        assert_eq!(out["last_human_comment"], Value::Null);
        assert_eq!(out["author_association"], "MEMBER");
    }

    fn referencing(number: u64, repo: &str, state: &str, href: &str) -> Value {
        let mut source = pr(number, repo, state);
        source["title"] = json!("A change");
        source["bodyHTML"] = json!(format!(
            r#"<p><a class="issue-link" href="{href}">see this</a></p>"#
        ));
        json!({"source":source, "url":"event", "actor":{"login":"reader"}})
    }

    #[test]
    fn a_timeline_event_can_outlive_its_reference() {
        let mut answer = single(vec![]);
        let node = &mut answer["data"]["repository"]["issueOrPullRequest"];
        let mut stale = referencing(12, "o/r", "OPEN", "https://github.com/other/r/issues/7");
        stale["source"]["bodyHTML"] = json!(
            r#"<code>#7</code><a href="https://github.com/other/r/issues/7">#7</a><a href="https://github.com/o/r/issues/70">#70</a>"#
        );
        let direct = referencing(
            12,
            "else/fork",
            "OPEN",
            "https://github.com/o/r/issues/7#issuecomment-9",
        );
        node["mentions"]["nodes"] = json!([stale, direct, direct, stale, null]);
        node["mentions"]["pageInfo"]["hasPreviousPage"] = json!(true);
        let out = issue(&Fake::new([answer]), &repo(), 7).unwrap();
        assert_eq!(out["mentioned_in_prs"].as_array().unwrap().len(), 1);
        assert_eq!(out["mentioned_in_prs"][0]["repo"], "else/fork");
        assert_eq!(out["mentioned_in_prs"][0]["evidence"], "body");
        let weak = out["cross_referenced_prs"].as_array().unwrap();
        assert_eq!(weak.len(), 1);
        assert_eq!(weak[0]["repo"], "o/r");
        assert_eq!(weak[0]["state"], "OPEN");
        assert_eq!(weak[0]["event_url"], "event");
        assert_eq!(weak[0]["referenced_by"], "reader");
        assert_eq!(out["pr_references_truncated"], true);
    }

    #[test]
    fn history_distinguishes_closed_from_merged_and_preserves_weak_events() {
        let mut answer = single(vec![]);
        let node = &mut answer["data"]["repository"]["issueOrPullRequest"];
        let closed = referencing(11, "o/r", "CLOSED", "https://github.com/O/R/issues/7");
        let merged = referencing(15, "o/r", "MERGED", "https://github.com/O/R/issues/7?x=y");
        node["mentions"]["nodes"] = json!([
            closed, closed, merged, {"source":pr(16, "o/r", "MERGED")},
            {"source":pr(18, "o/r", "CLOSED")},
        ]);
        node["allLinks"]["nodes"] = json!([pr(18, "O/R", "CLOSED")]);
        let out = issue(&Fake::new([answer]), &repo(), 7).unwrap();
        assert_eq!(out["mentioned_in_prs"], json!([]));
        let history = out["closed_unmerged_prs"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        let attempt = history.iter().find(|p| p["number"] == 11).unwrap();
        assert_eq!(attempt["title"], "A change");
        assert_eq!(attempt["url"], "https://github.com/o/r/pull/11");
        assert_eq!(attempt["state"], "CLOSED");
        assert!(history
            .iter()
            .any(|p| p["number"] == 18 && p["evidence"] == "linked"));
        assert_eq!(out["merged_prs"][0]["number"], 15);
        assert_eq!(out["cross_referenced_prs"][0]["number"], 16);
        assert_eq!(out["pr_references_truncated"], false);
    }

    #[test]
    fn explicit_links_win_even_beyond_the_open_summary_window() {
        let mut answer = single(vec![]);
        let node = &mut answer["data"]["repository"]["issueOrPullRequest"];
        node["closedByPullRequestsReferences"]["totalCount"] = json!(1);
        node["allLinks"]["nodes"] = json!([pr(8, "o/r", "OPEN")]);
        node["allLinks"]["pageInfo"]["hasNextPage"] = json!(true);
        let mut title = referencing(9, "o/r", "OPEN", "https://github.com/other/r/issues/7");
        title["source"]["titleHTML"] = json!(r#"<a href="https://github.com/o/r/issues/7">#7</a>"#);
        node["mentions"]["nodes"] = json!([{"source":pr(8, "o/r", "OPEN")}, title]);
        let out = issue(&Fake::new([answer]), &repo(), 7).unwrap();
        assert_eq!(out["linked_prs"][0]["number"], 8);
        assert_eq!(out.get("linked_prs_total"), None);
        assert_eq!(out["pr_references_truncated"], true);
        assert_eq!(out["mentioned_in_prs"][0]["evidence"], "title");
        assert_eq!(out["cross_referenced_prs"], json!([]));
    }

    #[test]
    fn linked_and_mentioning_prs() {
        let mut answer = single(vec![comment("a", "NONE")]);
        let issue_node = &mut answer["data"]["repository"]["issueOrPullRequest"];
        issue_node["closedByPullRequestsReferences"] = json!({
            "totalCount": 12,
            "nodes": [pr(6, "Someone/R-Fork", "OPEN"), pr(8, "o/r", "MERGED")],
        });
        issue_node["allLinks"]["nodes"] = json!([pr(8, "o/r", "MERGED")]);
        issue_node["assignees"] = json!({"totalCount": 11, "nodes": [{"login": "x"}]});
        issue_node["mentions"]["nodes"] = json!([
            {"source": pr(6, "Someone/R-Fork", "OPEN")}, // closes it: already linked
            {"source": pr(9, "o/r", "CLOSED")},
            referencing(10, "other/project", "OPEN", "https://github.com/o/r/issues/7"),
            referencing(10, "other/project", "OPEN", "https://github.com/o/r/issues/7"),
            {"source": {"__typename": "Issue"}},
            {},
        ]);
        issue_node["comments"]["totalCount"] = json!(150);
        issue_node["locked"] = json!(true);
        answer["data"]["repository"]["isArchived"] = json!(true);
        let out = issue(&Fake::new([answer]), &repo(), 7).unwrap();
        assert_eq!(out["linked_prs"][0]["repo"], "someone/r-fork");
        assert_eq!(out["linked_prs"].as_array().unwrap().len(), 1);
        assert_eq!(out["merged_prs"].as_array().unwrap().len(), 1);
        assert_eq!(out["merged_prs"][0]["number"], 8);
        assert_eq!(out["merged_prs"][0]["evidence"], "linked");
        assert_eq!(out["linked_prs_total"], 12);
        assert_eq!(out["assignees_total"], 11);
        let mentioned = out["mentioned_in_prs"].as_array().unwrap();
        assert_eq!(mentioned.len(), 1, "{mentioned:?}");
        assert_eq!(mentioned[0]["number"], 10);
        assert_eq!(mentioned[0]["repo"], "other/project");
        assert_eq!(out["archived"], true);
        assert_eq!(out["locked"], true);
        assert_eq!(out["comments_omitted"], 149);

        // Totals only when GitHub has more than is shown.
        let out = issue(&Fake::new([single(vec![])]), &repo(), 7).unwrap();
        assert_eq!(out.get("linked_prs_total"), None);
        assert_eq!(out.get("assignees_total"), None);
        assert_eq!(out["comments_omitted"], 0);
        assert_eq!(out["locked"], false);
    }
}

// --- policy files -----------------------------------------------------------

use std::collections::{HashMap, HashSet};

/// Name words (see [`words`]) of files and folders about AI and agents.
const AI_WORDS: &[&str] = &[
    "ai",
    "genai",
    "agent",
    "agents",
    "claude",
    "gemini",
    "copilot",
    "cursorrules",
];

/// Name words that make an AI word, or `llm`, a policy: `AI_POLICY`, `llm-usage`.
const POLICY_WORDS: &[&str] = &["policy", "policies", "guidelines", "usage", "disclosure"];

/// Stems, as written, of agent instructions: the only AI names enough on
/// their own in `docs/`, `doc/` and `Documentation/`, whose product
/// documentation (`docs/agent.md`, `docs/agents.md`) is full of AI words.
const AGENT_FILES: &[&str] = &["AGENTS", "CLAUDE", "GEMINI", "copilot-instructions"];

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

/// Policy files read per answer (besides the README and `--path` files),
/// and folders looked into.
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

/// Whether a file or folder name reads like a contribution / AI policy (in
/// a plain docs directory, `in_docs`, an AI word needs a policy word or must
/// be an agent instructions file). A list of people (`CONTRIBUTORS`) does not.
fn policy_name(name: &str, in_docs: bool) -> bool {
    let stem = stem(name);
    let words = words(&stem);
    let any = |set: &[&str]| words.iter().any(|w| set.contains(&w.as_str()));
    POLICY_STEMS.contains(&stem.replace('-', "_").as_str())
        || (words.iter().any(|w| w.starts_with("contribut"))
            && !matches!(squash(&stem).as_str(), "contributor" | "contributors"))
        || (any(POLICY_WORDS) && (any(AI_WORDS) || any(&["llm", "llms"])))
        || if in_docs {
            AGENT_FILES.contains(&name.split('.').next().unwrap_or_default())
        } else {
            any(AI_WORDS)
        }
}

fn is_text_file(name: &str) -> bool {
    split_name(name)
        .1
        .is_none_or(|ext| TEXT_EXTENSIONS.contains(&ext.as_str()))
}

fn is_policy_file(name: &str, in_docs: bool) -> bool {
    is_text_file(name) && policy_name(name, in_docs)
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

fn policy_folder(name: &str, in_docs: bool) -> Option<Folder> {
    let lower = name.to_lowercase();
    if name.starts_with('.') {
        None
    } else if lower.replace('-', "_") == "pull_request_template" {
        Some(Folder::Templates)
    } else if words(&lower).iter().any(|w| w.starts_with("contribut")) && policy_name(name, false) {
        Some(Folder::Contributing)
    } else if policy_name(name, in_docs) || POLICY_FOLDERS.contains(&lower.as_str()) {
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

/// A `--path` written as a path, as a repository path: no `./`, leading `/`,
/// `..` or `#anchor`. The caller of [`policy_files`] applies it; a path taken
/// from a URL ([`own_path`]) keeps a `#` that is part of a file's name.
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadmeFormat {
    Markdown,
    Rst,
    AsciiDoc,
    Org,
    Other,
}

impl ReadmeFormat {
    fn from_path(path: &str) -> Self {
        match split_name(path).1.as_deref() {
            Some("md" | "markdown" | "mdx" | "mdc") => Self::Markdown,
            Some("adoc" | "asciidoc") => Self::AsciiDoc,
            Some("org") => Self::Org,
            None | Some("txt" | "rst") => Self::Rst,
            _ => Self::Other,
        }
    }
}

// Within the first four columns, a tab always advances to column four.
fn markdown_indented(line: &str) -> bool {
    line.starts_with("    ") || line.trim_start_matches(' ').starts_with('\t')
}

fn markdown_block_start(text: &str) -> bool {
    if text.starts_with(['>', '|']) {
        return true;
    }
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let marker = match text.len() - rest.len() {
        0 => text.strip_prefix(['-', '*', '+']),
        1..=9 => rest.strip_prefix(['.', ')']),
        _ => None,
    };
    marker.is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t']))
}

fn asciidoc_delimiter(line: &str) -> bool {
    line.len() >= 4
        && line.starts_with(['-', '=', '.', '*', '_', '+', '/'])
        && line.bytes().all(|b| b == line.as_bytes()[0])
}

/// The line that closes the AsciiDoc block `line` opens: the delimiter again,
/// or for Markdown's fenced code (three backticks and a language) a bare fence.
fn asciidoc_block_end(line: &str) -> Option<&str> {
    match line.strip_prefix("```") {
        Some(language) => (!language.contains('`')).then_some("```"),
        None => asciidoc_delimiter(line).then_some(line),
    }
}

/// Legacy AsciiDoc titles have an underline within one character of the
/// title's length. A block attribute or caption can precede a delimited
/// block and is not a section title.
fn asciidoc_underlined_level(title: &str, next: &str) -> Option<usize> {
    if title.is_empty()
        || title.starts_with(char::is_whitespace)
        || title.starts_with(['[', '.', ':', '/'])
    {
        return None;
    }
    let underline = next.trim_end();
    let marker = underline.chars().next()?;
    let level = "=-~^+".find(marker)? + 1;
    (underline.len() >= 2
        && title.chars().count().abs_diff(underline.len()) <= 1
        && underline.chars().all(|c| c == marker))
    .then_some(level)
}

fn org_block<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let (directive, name) = line.split_ascii_whitespace().next()?.split_once('_')?;
    (directive.eq_ignore_ascii_case(prefix) && !name.is_empty()).then_some(name)
}

/// AsciiDoc and Org use a repeated prefix for heading depth. Ignore
/// heading-like text until the matching block delimiter closes.
fn prefixed_headings(lines: &[&str], format: ReadmeFormat) -> Vec<Heading> {
    let mut found = Vec::new();
    let mut block: Option<&str> = None;
    let (mark, max_level) = if format == ReadmeFormat::AsciiDoc {
        ('=', 6)
    } else {
        ('*', usize::MAX)
    };
    let all = lines;
    // The line the last heading ended on.
    let mut heading_end: Option<usize> = None;
    let mut lines = lines.iter().copied().enumerate().peekable();
    while let Some((line, raw)) = lines.next() {
        let text = raw.trim_end();
        if let Some(end) = block {
            let closed = if format == ReadmeFormat::AsciiDoc {
                text == end
            } else {
                org_block(text, "#+END").is_some_and(|name| name.eq_ignore_ascii_case(end))
            };
            if closed {
                block = None;
            }
            continue;
        }
        block = if format == ReadmeFormat::AsciiDoc {
            asciidoc_block_end(text)
        } else {
            org_block(text, "#+BEGIN")
        };
        if block.is_some() {
            continue;
        }
        // AsciiDoc also takes Markdown's `## Title`.
        let mark = if format == ReadmeFormat::AsciiDoc && text.starts_with('#') {
            '#'
        } else {
            mark
        };
        let rest = text.trim_start_matches(mark);
        let level = text.len() - rest.len();
        // A two-line title starts a block. Below a paragraph or a list
        // item, a line of `----` that is repeated further down opens a
        // listing instead, and the line above it is not a title.
        let starts_block = line.checked_sub(1).is_none_or(|above| {
            all[above].trim().is_empty()
                || all[above].starts_with('[')
                || heading_end == Some(above)
        });
        let opens_block = || {
            all.get(line + 1).is_some_and(|next| {
                let next = next.trim_end();
                all[line + 2..].iter().any(|later| later.trim_end() == next)
            })
        };
        if (1..=max_level).contains(&level) && rest.starts_with(' ') {
            found.push(Heading {
                line,
                level,
                text: rest.trim().to_owned(),
            });
            heading_end = Some(line);
        } else if format == ReadmeFormat::AsciiDoc {
            // Only a line that could be a title is worth the look ahead.
            if let Some(level) = lines
                .peek()
                .and_then(|(_, next)| asciidoc_underlined_level(text, next))
                .filter(|_| starts_block || !opens_block())
            {
                found.push(Heading {
                    line,
                    level,
                    text: text.to_owned(),
                });
                heading_end = Some(line + 1);
                lines.next();
            }
        }
    }
    found
}

/// The character of a setext / reStructuredText underline (`-----`).
fn underline(line: &str, markdown: bool) -> Option<char> {
    let text = line.trim();
    let first = text.chars().next()?;
    let indented = if markdown {
        markdown_indented(line)
    } else {
        line.len() - line.trim_start().len() > 3
    };
    (!indented
        && text.len() >= 3
        && UNDERLINE_CHARS.contains(first)
        && text.chars().all(|c| c == first))
    .then_some(first)
}

/// ATX (`## x`), underlined and `<h2>` headings outside fenced code.
/// Underline levels follow the order the characters first appear in (in
/// Markdown only `=`, level 1, and `-`, level 2, underline).
fn headings(lines: &[&str], format: ReadmeFormat) -> Vec<Heading> {
    let markdown = match format {
        ReadmeFormat::AsciiDoc | ReadmeFormat::Org => return prefixed_headings(lines, format),
        ReadmeFormat::Other => return Vec::new(),
        ReadmeFormat::Markdown => true,
        ReadmeFormat::Rst => false,
    };
    let mut found = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut underlines: Vec<char> = if markdown { vec!['=', '-'] } else { Vec::new() };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let indented = if markdown {
            markdown_indented(line)
        } else {
            line.starts_with("    ")
        };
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
        // Not a one-line code span: "```x```".
        if (text.starts_with("```") && !text.trim_start_matches('`').contains('`'))
            || text.starts_with("~~~")
        {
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
        if markdown && markdown_block_start(text) {
            continue;
        }
        let next = lines.get(i).and_then(|next| underline(next, markdown));
        let next = next.filter(|mark| !markdown || matches!(mark, '=' | '-'));
        if let (None, Some(mark)) = (underline(line, markdown), next) {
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

/// Whether a README heading introduces contribution or AI rules: an AI word
/// counts only next to a rule word (`AI policy`, `AI Coding Assistant`) and
/// never in the document's first heading (`title`), which names the project.
/// `Contributors` heads a list of people unless it is `For contributors` or
/// comes with `guide`.
fn heading_matches(text: &str, title: bool) -> bool {
    const AI: &str = " ai genai llm llms agent agents copilot generative ";
    const RULE: &str = " policy policies usage use generated assisted assistant assistants \
                        disclosure guidelines llm llms ";
    const GUIDE: &str = " guide guides guidelines guidance ";
    let words = words(text);
    let is = |list: &str, w: &str| list.contains(&format!(" {w} "));
    let people = |w: &str| matches!(w, "contributor" | "contributors");
    let ai = words.iter().position(|w| is(AI, w));
    ["贡献", "貢獻", "貢献"].iter().any(|w| text.contains(w))
        || words.iter().any(|w| w == "hacking")
        || words
            .iter()
            .any(|w| w.starts_with("contribu") && !people(w))
        || (words.iter().any(|w| people(w))
            && (words[0] == "for" || words.iter().any(|w| is(GUIDE, w))))
        || ai.is_some_and(|i| {
            !title && (words.iter().enumerate()).any(|(j, w)| j != i && is(RULE, w))
        })
}

struct Readme {
    /// Texts of the headings whose sections were kept.
    matched: Vec<String>,
    /// Those sections, each up to the next heading of the same or a higher
    /// level, or the next match.
    text: String,
    /// Every heading text (up to [`MAX_HEADINGS`]).
    headings: Vec<String>,
}

fn readme_sections(readme: &str, format: ReadmeFormat) -> Readme {
    let lines: Vec<&str> = readme.lines().collect();
    let found = headings(&lines, format);
    let matching: Vec<usize> = (0..found.len())
        .filter(|&k| heading_matches(&found[k].text, k == 0))
        .collect();
    let mut matched = Vec::new();
    let mut parts = Vec::new();
    // End of the section being read; a match inside it starts a part of its own.
    let mut until = 0;
    for (n, &k) in matching.iter().enumerate() {
        let heading = &found[k];
        until = found[k + 1..]
            .iter()
            .find(|next| next.level <= heading.level)
            .map_or(lines.len(), |next| next.line)
            .max(until);
        let end = matching
            .get(n + 1)
            .map_or(until, |&next| found[next].line.min(until));
        let mut section = &lines[heading.line..end];
        // Blank lines and the next heading's overline.
        while let [rest @ .., last] = section {
            if rest.is_empty()
                || !(last.trim().is_empty()
                    || (format == ReadmeFormat::Rst && underline(last, false).is_some()))
            {
                break;
            }
            section = rest;
        }
        parts.push(section.join("\n"));
        matched.push(heading.text.clone());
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

/// Link targets in `text`, in order: Markdown links (not images or
/// badges), reference definitions (not footnotes), HTML `href`s, bare URLs
/// (not those inside another link), and plain (or backticked) tokens with a
/// `/`, marked `true`: kept only when they name a listed file.
fn raw_links(text: &str) -> Vec<(String, bool)> {
    let bytes = text.as_bytes();
    let mut found: Vec<(usize, String, bool)> = Vec::new();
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
                    found.push((open, target.to_owned(), false));
                }
            }
            Some(b':') if !image && at_line_start(text, open) && bytes[open + 1] != b'^' => {
                let rest = &text[close + 2..];
                let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
                if let Some(target) = line.split_whitespace().next() {
                    taken.push((close + 2, close + 2 + line.len()));
                    found.push((open, target.to_owned(), false));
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
                found.push((at, text[start + 1..start + 1 + len].to_owned(), false));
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
        found.push((start, text[start..end].to_owned(), false));
    }
    let mut at = 0;
    for token in text.split([' ', '\t', '\n']) {
        let path = token.trim_matches(|c: char| !(c.is_alphanumeric() || "/._-".contains(c)));
        if path.contains('/')
            && !token.contains("://")
            && !taken.iter().any(|&(from, to)| from <= at && at < to)
        {
            found.push((at, path.to_owned(), true));
        }
        at += token.len() + 1;
    }
    found.sort_by_key(|(at, _, _)| *at);
    found
        .into_iter()
        .map(|(_, target, plain)| (target, plain))
        .collect()
}

#[derive(Debug, PartialEq)]
enum Link {
    /// A path in the repository, usable with `--path`.
    Repo(String),
    /// The URL of a file of the repository at another ref, which the listing
    /// of HEAD does not confirm.
    RepoUrl(String),
    /// Anything else.
    Web(String),
}

fn is_image(target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or_default();
    split_name(path.rsplit('/').next().unwrap_or_default())
        .1
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.as_str()))
}

/// A URL path with its `%XX` escapes read (`AI%20Policy.md` names
/// `AI Policy.md`). Left as written when that gives no text or a control
/// character.
fn percent_decode(path: &str) -> String {
    let hex = |byte: Option<&u8>| byte.and_then(|b| char::from(*b).to_digit(16));
    let bytes = path.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while let Some(&byte) = bytes.get(at) {
        match (byte, hex(bytes.get(at + 1)), hex(bytes.get(at + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.push(u8::try_from(high * 16 + low).unwrap_or(b'%'));
                at += 3;
            }
            _ => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out)
        .ok()
        .filter(|decoded| !decoded.contains(char::is_control))
        .unwrap_or_else(|| path.to_owned())
}

/// A repository path as the path of a URL: the reverse of [`percent_decode`]
/// for the ASCII characters a URL cannot carry as they are.
fn percent_encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if !c.is_ascii() || c.is_ascii_alphanumeric() || "/-._~".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", u32::from(c)));
        }
    }
    out
}

/// The ref and path of a file URL, still URL-encoded.
fn url_tail<'a>(url: &'a str, repo: &Repo) -> Option<&'a str> {
    let (_, rest) = url.split_once("://")?;
    let mut parts = rest.split(['?', '#']).next()?.splitn(5, '/');
    let (host, owner, name, kind, tail) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    let (git_ref, path) = tail.split_once('/')?;
    (matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "www.github.com"
    ) && owner.eq_ignore_ascii_case(&repo.owner)
        && name.eq_ignore_ascii_case(&repo.name)
        && matches!(kind, "blob" | "tree")
        && !git_ref.is_empty()
        && !path.trim_matches('/').is_empty())
    .then_some(tail)
}

/// How the `{ref}/{path}` tail of a file URL divides.
#[derive(Debug, PartialEq)]
struct UrlSplit {
    git_ref: String,
    path: String,
    /// The ref is what HEAD names, so `path` is certain and read as shown.
    at_head: bool,
}

/// The default branch is matched whole: `release/docs` is not `release` with
/// a path under `docs/`. Any other ref is taken to be one segment. It may
/// hold slashes, but the URL alone cannot say so: see [`other_reading`].
fn own_path(tail: &str, default_branch: Option<&str>) -> UrlSplit {
    // Split before decoding: `main%2Fnext` is one ref, not `main`.
    let head = tail
        .match_indices('/')
        .find(|(at, _)| Some(percent_decode(&tail[..*at]).as_str()) == default_branch);
    if let Some((at, _)) = head {
        return UrlSplit {
            git_ref: percent_decode(&tail[..at]),
            path: normalize(&percent_decode(&tail[at + 1..])),
            at_head: true,
        };
    }
    let (git_ref, path) = tail.split_once('/').expect("validated ref/path URL");
    let git_ref = percent_decode(git_ref);
    UrlSplit {
        at_head: git_ref == "HEAD",
        git_ref,
        path: normalize(&percent_decode(path)),
    }
}

/// The listed file a URL names if its ref holds more slashes than
/// [`own_path`] assumes. Nothing confirms that such a ref exists, so this is
/// only ever suggested, never read in place of the path that was asked for.
fn other_reading<'a>(split: &UrlSplit, known: &'a HashSet<String>) -> Option<&'a str> {
    let commit = split.git_ref.len() == 40 && split.git_ref.bytes().all(|c| c.is_ascii_hexdigit());
    if commit {
        return None;
    }
    known
        .iter()
        .filter(|listed| {
            split
                .path
                .strip_suffix(listed.as_str())
                .is_some_and(|front| front.ends_with('/'))
        })
        .max_by_key(|listed| listed.len())
        .map(String::as_str)
}

#[derive(PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub enum PolicyPath {
    Path(String),
    /// The URL without its query and fragment: they do not change what is
    /// read, and a pasted query can hold a token that must not be stored.
    Url {
        original: String,
        #[serde(skip)]
        tail: String,
    },
}

impl PolicyPath {
    pub fn parse(path: &str, repo: &Repo) -> Result<Self> {
        let lower = path.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Ok(Self::Path(clean_path(path)));
        }
        let Some(tail) = url_tail(path, repo) else {
            bail!("--path reads files of {repo}; {path} is not one of them: open it yourself");
        };
        if let Some(path) = tail.strip_prefix("HEAD/") {
            return Ok(Self::Path(normalize(&percent_decode(path))));
        }
        Ok(Self::Url {
            original: path.split(['?', '#']).next().unwrap_or(path).to_owned(),
            tail: tail.to_owned(),
        })
    }
}

/// A raw target found in the file at `path`: external URLs as they are,
/// repository targets resolved against the file's directory, without
/// `#anchor` or `?query`. Plain tokens (`plain`) are read from the root
/// unless they start with `./` or `../`, and must name a listed file (`known`
/// holds every listed repository file). A file URL at another ref stays a URL
/// unless its path is listed. `default_branch` is `None` for a file of
/// `owner/.github`, where every file URL stays as written.
fn classify(
    raw: &str,
    plain: bool,
    path: &str,
    repo: &Repo,
    known: &HashSet<String>,
    default_branch: Option<&str>,
) -> Option<Link> {
    let raw = raw.trim();
    let raw = (raw.strip_prefix('<').and_then(|r| r.strip_suffix('>'))).unwrap_or(raw);
    // Not an anchor, a nested link (`[Roadmap`) or a cut `<a b>`.
    if raw.is_empty() || raw.starts_with(['#', '[', '<']) || raw.contains(char::is_whitespace) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        if let Some(tail) = url_tail(raw, repo) {
            let split = own_path(tail, default_branch);
            // A `#` in the name would be read as an anchor by `--path`.
            let certain =
                split.at_head && default_branch.is_some() && clean_path(&split.path) == split.path;
            return Some(if certain || known.contains(&split.path) {
                Link::Repo(split.path)
            } else {
                Link::RepoUrl(raw.to_owned())
            });
        }
        let page = lower.split("://").nth(1)?;
        let front = format!("github.com/{}", repo.key());
        if page
            .trim_start_matches("www.")
            .split(['?', '#'])
            .next()
            .is_some_and(|p| p.trim_end_matches('/') == front)
        {
            return None;
        }
        let host = page.split(['/', '?', '#']).next()?;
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
    if plain
        && !raw
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-#".contains(c))
    {
        return None;
    }
    let target = raw.split(['#', '?']).next().unwrap_or_default();
    // A Markdown destination is a URL; a plain token is a path as written.
    let decoded = if plain {
        target.to_owned()
    } else {
        percent_decode(target)
    };
    let target = decoded.as_str();
    let resolved = if let Some(rooted) = target.strip_prefix('/') {
        normalize(rooted)
    } else if plain && !target.starts_with("./") && !target.starts_with("../") {
        normalize(target)
    } else {
        // Under a `\0` root: `../../issues/new` leaves the repository.
        let rooted = normalize(&format!("\0/{}", join(parent(path), target)));
        rooted.strip_prefix("\0/")?.to_owned()
    };
    if resolved.is_empty() || is_image(&resolved) || (plain && !known.contains(&resolved)) {
        return None;
    }
    Some(Link::Repo(resolved))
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
    symlink: bool,
}

/// What the listing request found.
#[derive(Default)]
struct Listing {
    /// Policy files and the README, in listing order.
    wanted: Vec<Wanted>,
    readme: Option<String>,
    /// (owner/.github, lower-priority general document, path).
    other_docs: Vec<(bool, bool, String)>,
    /// Every repository file seen, and those that are symbolic links.
    known: HashSet<String>,
    symlinks: HashSet<String>,
    /// Folders looked into: (JSON pointer of the entry, in `owner/.github`, path).
    folders: Vec<(String, bool, String)>,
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
        let root_readme = !org
            && dir.is_empty()
            && stem == "readme"
            && (is_text_file(name)
                || matches!(
                    split_name(name).1.as_deref(),
                    Some("textile" | "pod" | "rdoc" | "mediawiki" | "creole")
                ));

        // Prefer a parsable README, then one with an explicit extension.
        let readme = root_readme
            && !symlink
            && (self.readme.as_ref()).is_none_or(|old| {
                is_text_file(name)
                    && (!is_text_file(old) || (!old.contains('.') && name.contains('.')))
            });
        let policy = (root_readme && symlink)
            || match folder {
                Some(Folder::Templates) => is_text_file(name),
                Some(Folder::Contributing) => {
                    is_policy_file(name, false)
                        || (is_text_file(name) && matches!(stem.as_str(), "readme" | "index"))
                }
                // `docs/agents/*.md` are product pages; `.github/agents/` and
                // a root `agent_docs/` hold instructions.
                Some(Folder::Other) => is_policy_file(
                    name,
                    dir.split_once('/').is_some_and(|(top, _)| top != ".github"),
                ),
                None => is_policy_file(name, !matches!(dir, "" | ".github")),
            };
        if readme {
            self.wanted.retain(|w| !w.readme);
            self.readme = Some(path.clone());
        } else if !policy {
            if folder.is_none() && is_other_doc(name, dir) {
                let squashed = squash(&stem);
                let rule = RULE_DOCS.iter().any(|d| squashed.starts_with(d));
                self.other_docs.push((org, !rule, path));
            }
            return;
        }
        self.wanted.push(Wanted {
            org,
            path,
            readme,
            extra: false,
            symlink,
        });
    }
}

fn list(data: &Value) -> Listing {
    let mut listing = Listing::default();
    for (org, source) in [(false, "repository"), (true, "org")] {
        for (alias, dir) in POLICY_DIRS {
            for (k, entry) in entries(&data[source][alias]).enumerate() {
                match entry["type"].as_str() {
                    Some("blob") => listing.file(org, dir, entry, None),
                    Some("tree") => {
                        let name = entry["name"].as_str().unwrap_or_default();
                        let in_docs = !matches!(*dir, "" | ".github");
                        let Some(folder) = policy_folder(name, in_docs) else {
                            continue;
                        };
                        let path = join(dir, name);
                        let pointer = format!("/{source}/{alias}/entries/{k}");
                        listing.folders.push((pointer, org, path.clone()));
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

/// One request for `HEAD:{path}` of each (in `owner/.github`, path), answered
/// as `f0`, `f1`, ...: a file's text or a folder's entries. A missing path is
/// a null object; any error fails the whole read, since caching the rest
/// would hide a file for a day.
fn read_objects<'a>(
    api: &dyn Api,
    repo: &Repo,
    paths: impl Iterator<Item = (bool, &'a str)>,
    what: &str,
) -> Result<Value> {
    let parts: Vec<String> = paths
        .enumerate()
        .map(|(i, (org, path))| {
            format!(
                "f{i}: repository(owner: $owner, name: {}) {{ object(expression: {}) {{ ... on Blob {{ text byteSize isBinary }} ... on Tree {{ entries {{ name type mode }} }} }} }}",
                serde_json::to_string(if org { ".github" } else { repo.name.as_str() }).unwrap_or_default(),
                serde_json::to_string(&format!("HEAD:{path}")).unwrap_or_default(),
            )
        })
        .collect();
    let query = format!("query($owner: String!) {{ {} }}", parts.join("\n"));
    let (data, errors) = api.graphql(&query, &json!({ "owner": repo.owner }))?;
    if let Some(error) = errors.first() {
        bail!("{repo}: {what} failed: {}", error.message);
    }
    Ok(data)
}

/// The policy files of `repo` and of `{owner}/.github`, the README's
/// contribution / AI sections, and any `extra` repository paths. One request
/// lists the directories, one more the folders looked into (when there are
/// any), one reads the files.
pub fn policy_files(api: &dyn Api, repo: &Repo, extra: &[PolicyPath]) -> Result<Value> {
    let tree = |alias: &str, dir: &str| {
        format!(
            "{alias}: object(expression: {}) {{ ... on Tree {{ entries {{ name type mode }} }} }}",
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
          repository(owner: $owner, name: $name) {{ nameWithOwner description isArchived pushedAt hasIssuesEnabled hasPullRequestsEnabled pullRequestCreationPolicy defaultBranchRef {{ name }} isFork parent {{ nameWithOwner }} {trees} }}
          {org}
        }}"
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name });
    let (mut data, errors) = api.graphql(&query, &variables)?;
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
    let mut listing = list(&data);
    // The folders looked into: one more request lists them as their entries' `object`.
    listing.folders.sort_by_key(|(_, _, path)| {
        match policy_folder(path.rsplit('/').next().unwrap_or_default(), false) {
            Some(Folder::Templates) => 0,
            Some(Folder::Contributing) => 1,
            _ => 2,
        }
    });
    let skipped_folders = listing
        .folders
        .split_off(MAX_FILES.min(listing.folders.len()));
    if !listing.folders.is_empty() {
        let paths = listing
            .folders
            .iter()
            .map(|(_, org, path)| (*org, path.as_str()));
        let read = read_objects(api, repo, paths, "listing policy folders")?;
        for (i, (pointer, _, _)) in listing.folders.iter().enumerate() {
            if let Some(entry) = data.pointer_mut(pointer) {
                entry["object"] = read[format!("f{i}")]["object"].clone();
            }
        }
        listing = list(&data);
    }

    let listed_dirs: HashSet<&str> = POLICY_DIRS
        .iter()
        .map(|(_, dir)| *dir)
        .chain(
            listing
                .folders
                .iter()
                .filter(|(pointer, org, _)| {
                    !org && data
                        .pointer(pointer)
                        .is_some_and(|entry| entry["object"]["entries"].is_array())
                })
                .map(|(_, _, path)| path.as_str()),
        )
        .collect();
    let Listing {
        mut wanted,
        readme: readme_path,
        mut other_docs,
        known,
        symlinks,
        ..
    } = listing;
    let mut extras: Vec<String> = Vec::new();
    let default_branch = data["repository"]["defaultBranchRef"]["name"].as_str();
    let mut origins: HashMap<String, Vec<(&str, UrlSplit)>> = HashMap::new();
    for request in extra {
        let path = match request {
            PolicyPath::Path(path) => path.clone(),
            PolicyPath::Url { original, tail } => {
                let split = own_path(tail, default_branch);
                let path = split.path.clone();
                origins
                    .entry(path.clone())
                    .or_default()
                    .push((original, split));
                path
            }
        };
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
                symlink: symlinks.contains(path),
            }),
        }
    }
    // Asked for by path: answer with those files only. The plain call has
    // the rest, and repeating it would bury the file that was asked for.
    let only_paths = !extras.is_empty();
    if only_paths {
        wanted.retain(|w| w.extra);
    }
    let shown = |org: bool, path: &str| {
        if org {
            format!(
                "https://github.com/{}/.github/blob/HEAD/{}",
                repo.owner,
                percent_encode(path)
            )
        } else {
            path.to_owned()
        }
    };

    // At most MAX_FILES policy files, MAX_FOLDER_FILES of them from any one
    // folder looked into: the root's before deeper ones; at one depth
    // contributing guides and PR templates, then AI files, then the rest;
    // the others are named under `not_read`.
    let mut ranked: Vec<usize> = (0..wanted.len())
        .filter(|&i| !wanted[i].readme && !wanted[i].extra)
        .collect();
    ranked.sort_by_key(|&i| {
        let w = &wanted[i];
        let name = w.path.rsplit('/').next().unwrap_or_default();
        let first =
            stem(name).starts_with("contribut") || squash(&w.path).contains("pullrequesttemplate");
        (
            w.path.matches('/').count(),
            !first,
            !is_ai_name(name),
            w.org,
        )
    });
    let mut dropped: HashSet<usize> = HashSet::new();
    let mut not_read: Vec<String> = if only_paths {
        Vec::new()
    } else {
        skipped_folders
            .iter()
            .map(|(_, org, path)| format!("{}/", shown(*org, path)))
            .collect()
    };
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
    // In reading order.
    let mut found_links: Vec<Link> = Vec::new();
    let mut readme_headings: Vec<String> = Vec::new();
    // Repository paths whose whole text is in the answer.
    let mut answered: HashSet<String> = HashSet::new();
    let org_repo = Repo {
        owner: repo.owner.clone(),
        name: ".github".to_owned(),
    };
    let no_files: HashSet<String> = HashSet::new();
    if !wanted.is_empty() {
        // A blob has no file mode. Read the unlisted parents in the same
        // batch so explicit paths can be recognized as symbolic links.
        let mut parents: Vec<_> = wanted
            .iter()
            .filter(|w| w.extra && !known.contains(&w.path))
            .map(|w| parent(&w.path))
            .filter(|dir| !listed_dirs.contains(dir))
            .collect();
        parents.sort_unstable();
        parents.dedup();
        let paths = wanted
            .iter()
            .map(|w| (w.org, w.path.as_str()))
            .chain(parents.iter().map(|dir| (false, *dir)));
        let blob_data = read_objects(api, repo, paths, "reading policy files")?;
        let object = |i: usize| &blob_data[format!("f{i}")]["object"];
        let mut extra_symlinks = HashSet::new();
        for (i, dir) in parents.iter().enumerate() {
            for entry in entries(object(wanted.len() + i)) {
                if entry["mode"].as_u64() == Some(SYMLINK_MODE) {
                    if let Some(name) = entry["name"].as_str() {
                        extra_symlinks.insert(join(dir, name));
                    }
                }
            }
        }
        // Symbolic links: their text is the target path.
        let targets: HashMap<usize, String> = wanted
            .iter()
            .enumerate()
            .filter(|(i, w)| {
                (w.symlink || extra_symlinks.contains(&w.path)) && object(*i)["entries"].is_null()
            })
            .filter_map(|(i, w)| {
                let target = object(i)["text"].as_str()?.trim();
                Some((i, normalize(&join(parent(&w.path), target))))
            })
            .collect();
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
                    || (!only_paths && !w.org && Some(target) == readme_path.as_ref());
                let target_shown = shown(w.org, target);
                if !read && !not_read.contains(&target_shown) {
                    not_read.push(target_shown);
                }
                files.push(json!({ "source": source, "path": path, "symlink_to": target }));
                continue;
            }
            let full = blob["text"].as_str().unwrap_or_default();
            if !w.org && Some(path) == readme_path.as_ref() {
                let parts = readme_sections(full, ReadmeFormat::from_path(path));
                readme_headings = parts.headings;
                if w.readme {
                    if parts.matched.is_empty() {
                        if readme_headings.is_empty() && !full.trim().is_empty() {
                            not_read.push(path.clone());
                        }
                        continue;
                    }
                    let (text, truncated) = truncate(&parts.text, README_SECTION_CHARS);
                    for (raw, plain) in raw_links(&text) {
                        found_links.extend(classify(
                            &raw,
                            plain,
                            path,
                            repo,
                            &known,
                            default_branch,
                        ));
                    }
                    files.push(json!({
                        "source": source,
                        "path": path,
                        "section": parts.matched.join("; "),
                        "file_bytes": blob["byteSize"],
                        "truncated": truncated,
                        "text": text,
                    }));
                    continue;
                }
            }
            let shown_path = shown(w.org, path);
            if !w.org {
                answered.insert(path.clone());
            }
            let (text, truncated) = truncate(full, POLICY_TEXT_CHARS);
            // A file of `owner/.github` links within that repository. A copy
            // of a file already shown has links of its own: relative ones
            // start from where the copy is.
            let (home, listed) = if w.org {
                (&org_repo, &no_files)
            } else {
                (repo, &known)
            };
            for (raw, plain) in raw_links(&text) {
                match classify(
                    &raw,
                    plain,
                    path,
                    home,
                    listed,
                    if w.org { None } else { default_branch },
                ) {
                    Some(Link::Repo(target)) if w.org => {
                        found_links.push(Link::Web(shown(true, &target)));
                    }
                    Some(Link::RepoUrl(url)) if w.org => found_links.push(Link::Web(url)),
                    Some(link) => found_links.push(link),
                    None => {}
                }
            }
            if let Some(first) = seen.get(full) {
                files.push(json!({ "source": source, "path": path, "same_as": first }));
                continue;
            }
            seen.insert(full, shown_path);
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

    // Different URLs can refer to the same HEAD object. Read it once, then
    // return each URL with the ref that the HEAD read could not honor.
    if !origins.is_empty() {
        let mut annotated = Vec::new();
        for file in files {
            let path = file["path"].as_str().unwrap_or_default();
            if let Some(urls) = origins.get(path) {
                for (url, split) in urls {
                    let mut entry = file.clone();
                    entry["from_url"] = json!(url);
                    if !split.at_head {
                        entry["ref_ignored"] = json!(split.git_ref);
                        entry["note"] = json!(if entry["missing"] != json!(true) {
                            "Read at HEAD. The ref in the original URL was ignored.".to_owned()
                        } else if let Some(listed) = other_reading(split, &known) {
                            format!("Not found at HEAD, the only ref read. If the ref in the URL contains a slash, the URL may mean {listed}, which exists at HEAD.")
                        } else {
                            "Not found at HEAD, the only ref read.".to_owned()
                        });
                    }
                    annotated.push(entry);
                }
            } else {
                annotated.push(file);
            }
        }
        files = annotated;
    }

    // The repository's own files before other URLs, in reading order; none to a file whose
    // whole text is already here.
    found_links.sort_by_key(|link| matches!(link, Link::Web(_)));
    let mut unique: HashSet<String> = HashSet::new();
    let mut outbound: Vec<String> = Vec::new();
    for link in found_links {
        if matches!(&link, Link::Repo(path) if answered.contains(path)) {
            continue;
        }
        let (Link::Repo(target) | Link::RepoUrl(target) | Link::Web(target)) = link;
        if unique.insert(target.clone()) {
            outbound.push(target);
        }
    }
    let links_truncated = outbound.len() > MAX_LINKS;
    outbound.truncate(MAX_LINKS);

    let other_docs_truncated = !only_paths && other_docs.len() > MAX_OTHER_DOCS;
    other_docs.sort_by_key(|(org, general, _)| (*org, *general));
    let docs: Vec<String> = other_docs
        .into_iter()
        .take(if only_paths { 0 } else { MAX_OTHER_DOCS })
        .map(|(org, _, path)| shown(org, &path))
        .collect();
    let mut searched = format!(
        "{}: /, .github/, docs/, doc/, Documentation/ (and one level into PR-template, contributing, AI and process folders)",
        repo.key()
    );
    if with_org {
        searched += &format!("; {}/.github: the same", repo.owner);
    }
    searched += "; README sections on contributing / AI";
    if only_paths {
        searched = "only the paths asked for with --path".to_owned();
    }
    let meta = &data["repository"];
    // GitHub's own switches: a mirror that takes patches elsewhere has them off.
    let pull_requests = if meta["hasPullRequestsEnabled"] == json!(false) {
        "disabled"
    } else if meta["pullRequestCreationPolicy"] == "COLLABORATORS_ONLY" {
        "collaborators_only"
    } else {
        "enabled"
    };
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
        "description": meta["description"],
        "archived": meta["isArchived"],
        "pushed_at": meta["pushedAt"],
        "issues_enabled": meta["hasIssuesEnabled"],
        "pull_requests": pull_requests,
        "fork_of": fork_of,
        "moved_to": moved_to,
        "searched": searched,
        "files": files,
        "not_read": not_read,
        "other_docs": docs,
        "other_docs_truncated": other_docs_truncated,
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
            "llm-usage.rst",
        ] {
            assert!(is_policy_file(name, false), "{name}");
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
            // `llm` alone is an index for models, not a rule.
            "llms.txt",
            "llms-full.txt",
        ] {
            assert!(!is_policy_file(name, false), "{name}");
        }
        // In docs/ an AI word alone is product documentation (pydantic-ai,
        // openai-agents-python, systemd).
        for name in [
            "AGENTS.md",
            "CLAUDE.md",
            "GEMINI.md",
            "copilot-instructions.md",
            "AI_POLICY.md",
            "ai-usage.md",
            "GENAI_GUIDELINES.md",
            "contributing.md",
            "CONTRIBUTE.md",
            "SubmittingPatches",
        ] {
            assert!(is_policy_file(name, true), "{name}");
        }
        for name in [
            "agent.md",
            "agents.md",
            "running_agents.md",
            "multi_agent.md",
            "PASSWORD_AGENTS.md",
            "version-policy.md",
        ] {
            assert!(!is_policy_file(name, true), "{name}");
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
            assert!(policy_folder(name, false) == folder, "{name}");
        }
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate("héllo", 2), ("hé…".to_owned(), true));
        assert_eq!(truncate("hi", 2), ("hi".to_owned(), false));
    }

    #[test]
    fn finds_readme_sections() {
        use ReadmeFormat::{Markdown, Rst};
        // (README, format, matched headings, kept text)
        let cases: &[(&str, ReadmeFormat, &[&str], &str)] = &[
            (
                "# Tool\nintro\n## Install\nx\n## Contributing\nPRs welcome!\n### Setup\nrun it\n## License\nMIT\n",
                Markdown,
                &["Contributing"],
                "## Contributing\nPRs welcome!\n### Setup\nrun it",
            ),
            (
                "# T\n## Contributors\navatars\n## Contributing\nPRs welcome\n## License\nMIT",
                Markdown,
                &["Contributing"],
                "## Contributing\nPRs welcome",
            ),
            (
                "# pugixml\nintro\n## AI policy\nAI-generated pull requests will be closed.\n",
                Markdown,
                &["AI policy"],
                "## AI policy\nAI-generated pull requests will be closed.",
            ),
            (
                "## Contributing\nrun:\n```bash\n# Install dependencies\nnpm i\n```\n~~~c\n#include <x>\n~~~\nthen PR\n## License\nx",
                Markdown,
                &["Contributing"],
                "## Contributing\nrun:\n```bash\n# Install dependencies\nnpm i\n```\n~~~c\n#include <x>\n~~~\nthen PR",
            ),
            (
                "Tool\n====\nintro\n\nContributing\n------------\nPRs welcome\n\nLicense\n-------\nMIT",
                Markdown,
                &["Contributing"],
                "Contributing\n------------\nPRs welcome",
            ),
            (
                "=====\nnumpy\n=====\nintro\n\nContributing\n============\nsee guide\n\nSub\n---\nmore\n\n=======\nLicense\n=======\nBSD",
                Rst,
                &["Contributing"],
                "Contributing\n============\nsee guide\n\nSub\n---\nmore",
            ),
            (
                "<h1 align=\"center\">X</h1>\n<h2>Contributing</h2>\nsend PRs\n<h2>License</h2>\nMIT",
                Markdown,
                &["Contributing"],
                "<h2>Contributing</h2>\nsend PRs",
            ),
            (
                "# T\n  ## Contributing\nok\n    ## not a heading\nstill\n## Next",
                Markdown,
                &["Contributing"],
                "  ## Contributing\nok\n    ## not a heading\nstill",
            ),
            ("# 项目\n## 贡献\n欢迎\n## 许可\nMIT", Markdown, &["贡献"], "## 贡献\n欢迎"),
            // A match inside another one is a part of its own, not skipped.
            (
                "# T\n## Contributing\nx\n### AI use\ny\n### Tests\nt\n## License\nz",
                Markdown,
                &["Contributing", "AI use"],
                "## Contributing\nx\n\n### AI use\ny\n### Tests\nt",
            ),
            (
                "# Contributing\nintro\n## AI policy\nno AI\n## Style\ntabs",
                Markdown,
                &["Contributing", "AI policy"],
                "# Contributing\nintro\n\n## AI policy\nno AI\n## Style\ntabs",
            ),
            // An AI word in the title names the project (ai-agents-for-beginners);
            // without a rule word it is not a rule (lsd). A later level-1
            // heading is a section like any other.
            (
                "# AI Agents for Beginners - A Course\nintro\n## Lessons\nx\n## Contributing\nPRs\n## Trademarks\nt",
                Markdown,
                &["Contributing"],
                "## Contributing\nPRs",
            ),
            (
                "# LSD\n### Pochi is an AI agent designed for software development.\nsponsor\n# AI usage\nx\n# Contributing\nyes",
                Markdown,
                &["AI usage", "Contributing"],
                "# AI usage\nx\n\n# Contributing\nyes",
            ),
            (
                "# T\n## Contributors Guide\na\n## For Contributors\nb\n## Contributors ✨\nc\n## Thanks to our contributors\nd\n## Code Contributors\ne",
                Markdown,
                &["Contributors Guide", "For Contributors"],
                "## Contributors Guide\na\n\n## For Contributors\nb",
            ),
            // A one-line code span opens no fence; `~~~` under a line opens one.
            ("# T\n```x```\n## Contributing\nok", Markdown, &["Contributing"], "## Contributing\nok"),
            ("# T\nContributing\n~~~\ncode\n~~~\n## Hacking\nh", Markdown, &["Hacking"], "## Hacking\nh"),
            (
                "# T\n## AI Policy\nno AI\n## Install\nx\n## Contributing\nPRs\n",
                Markdown,
                &["AI Policy", "Contributing"],
                "## AI Policy\nno AI\n\n## Contributing\nPRs",
            ),
            ("# Tool\n#hashtag contributing\n", Markdown, &[], ""),
            ("# T\n## Install\nx", Markdown, &[], ""),
        ];
        for (readme, format, matched, text) in cases {
            let parts = readme_sections(readme, *format);
            assert_eq!(parts.matched, *matched, "{readme}");
            assert_eq!(parts.text, *text, "{readme}");
        }
        // Code and block markers cannot start a setext heading.
        for body in [
            "\t# run tests\n \tmake test\nNo AI PRs.",
            "A paragraph\n\t---\nNo AI PRs.",
            "- Run tests\n- Sign the CLA\n---",
            "12) Send a PR\n---",
            "> Review it\n---",
            "| Rule |\n---",
        ] {
            let section = format!("## Contributing\n{body}");
            let readme = format!("# Project\n{section}\n## License\nMIT");
            let parts = readme_sections(&readme, Markdown);
            assert_eq!(parts.headings, ["Project", "Contributing", "License"]);
            assert_eq!(parts.text, section);
        }
        // Badges and link targets are not part of a heading's text.
        assert_eq!(
            readme_sections(
                "# pugixml [![Actions Status](https://x/badge.svg)](https://x) [x\n## [Contributing](CONTRIBUTING.md)",
                Markdown
            )
            .headings,
            ["pugixml [x", "Contributing"]
        );
        // Every heading is listed, matched or not, fenced lines excluded.
        assert_eq!(
            readme_sections("# T\n## Install\nx", Markdown).headings,
            ["T", "Install"]
        );
        assert_eq!(
            readme_sections(cases[3].0, Markdown).headings,
            ["Contributing", "License"]
        );
    }

    #[test]
    fn a_pasted_url_names_the_file_it_shows() {
        let repo: Repo = "o/r".parse().unwrap();
        let known = HashSet::from(["docs/AI Policy.md".to_owned(), "AGENTS.md".to_owned()]);
        let split = |url: &str| own_path(url_tail(url, &repo).unwrap(), Some("main"));
        let path = |url: &str| {
            let split = split(url);
            (split.git_ref, split.path)
        };
        assert_eq!(
            split("https://github.com/o/r/blob/main/docs/AI%20Policy.md"),
            UrlSplit {
                git_ref: "main".into(),
                path: "docs/AI Policy.md".into(),
                at_head: true,
            }
        );
        assert!(split("https://github.com/o/r/blob/HEAD/crates/x.md").at_head);
        assert_eq!(
            split("https://github.com/o/r/blob/v1.2.3/AGENTS.md"),
            UrlSplit {
                git_ref: "v1.2.3".into(),
                path: "AGENTS.md".into(),
                at_head: false,
            }
        );
        // The URL cannot say where a ref with slashes ends. The listed file it
        // may mean is suggested; the longest match is the likeliest.
        let other = |url: &str| other_reading(&split(url), &known);
        for (url, listed) in [
            ("release/1.0/docs/AI%20Policy.md", Some("docs/AI Policy.md")),
            ("release/1.0/AGENTS.md", Some("AGENTS.md")),
            ("v1.2.3/crates/foo/AGENTS.md", Some("AGENTS.md")),
            ("v1.2.3/AGENTS.md", None),
            ("v1.2.3/crates/MY_AGENTS.md", None),
        ] {
            let url = format!("https://github.com/o/r/blob/{url}");
            assert_eq!(other(&url), listed, "{url}");
        }
        // A commit has no slashes.
        let commit = format!("https://github.com/o/r/blob/{}/x/AGENTS.md", "a".repeat(40));
        assert_eq!(other(&commit), None);
        // A default branch with a slash is matched whole.
        let on = |branch| {
            let url = "https://github.com/o/r/blob/release/docs/AGENTS.md";
            let split = own_path(url_tail(url, &repo).unwrap(), branch);
            (split.git_ref, split.path)
        };
        assert_eq!(
            on(Some("release/docs")),
            ("release/docs".into(), "AGENTS.md".into())
        );
        assert_eq!(
            on(Some("main")),
            ("release".into(), "docs/AGENTS.md".into())
        );
        assert_eq!(on(None), ("release".into(), "docs/AGENTS.md".into()));
        // An escaped slash is part of the ref.
        for (tail, expected) in [
            ("main%2Fnext/AGENTS.md", ("main/next", "AGENTS.md", false)),
            (
                "release%2Fdocs/AGENTS.md",
                ("release/docs", "AGENTS.md", false),
            ),
            ("main/a%2Fb.md", ("main", "a/b.md", true)),
        ] {
            let split = own_path(tail, Some("main"));
            assert_eq!(
                (split.git_ref.as_str(), split.path.as_str(), split.at_head),
                expected
            );
        }
        assert!(own_path("release%2Fdocs/AGENTS.md", Some("release/docs")).at_head);
        let sha = "a".repeat(40);
        assert_eq!(
            path(&format!(
                "https://github.com/o/r/blob/{sha}/docs/%E6%96%87.md#L3"
            )),
            (sha, "docs/文.md".into())
        );
        assert_eq!(
            path("https://github.com/o/r/blob/main/docs/%2E%2E/%2E%2E/x.md"),
            path("https://github.com/o/r/blob/main/docs/../../x.md")
        );
        // Not an escape, not text, a control character: as written.
        for same in ["100%.md", "a%2", "a%ZZb.md", "a%FFb.md", "a%00b.md"] {
            assert_eq!(percent_decode(same), same);
        }
    }

    fn links_of(text: &str, path: &str, known: &[&str]) -> Vec<String> {
        let known: HashSet<String> = known.iter().map(|k| (*k).to_owned()).collect();
        let repo: Repo = "o/r".parse().unwrap();
        let mut out: Vec<String> = Vec::new();
        for (raw, plain) in raw_links(text) {
            let target = match classify(&raw, plain, path, &repo, &known, Some("main")) {
                Some(Link::Repo(p) | Link::RepoUrl(p) | Link::Web(p)) => p,
                None => continue,
            };
            if !out.contains(&target) {
                out.push(target);
            }
        }
        out
    }

    #[test]
    fn file_names_in_prose_and_the_front_page_are_not_links() {
        // ruffle: "writes `flashlog.txt`"; pyo3: a link to its own front page.
        let text = "Writes `flashlog.txt`; see `docs/dev/style.md`, `docs/gone.md` and \
                    [license](https://github.com/O/R#license) or [us](https://github.com/o/r/).";
        assert_eq!(
            links_of(
                text,
                "CONTRIBUTING.md",
                &["flashlog.txt", "docs/dev/style.md"]
            ),
            ["docs/dev/style.md"]
        );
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
            // A destination is a URL: `%20` is a space in the file's name.
            (
                "[p](docs/AI%20Policy.md) [u](https://github.com/o/r/blob/main/docs/AI%20Policy.md?plain=1) \
                 [w](docs/100%25.md) [odd](docs/a%ZZb.md)",
                "README.md",
                &["docs/AI Policy.md", "docs/100%.md", "docs/a%ZZb.md"],
            ),
            // Paths, backticked or not, count only when they name a listed file.
            (
                "Read `./AGENT_POLICY.md` and `docs/devel/llm-usage.rst`, run `cargo test`, \
                 see `SubmittingPatches` and `docs/x.md`.",
                "docs/AGENTS.md",
                &["docs/AGENT_POLICY.md", "docs/devel/llm-usage.rst"],
            ),
            (
                "you MUST read:\n\n* Documentation/process/coding-assistants.rst\n\nand not src/main.rs or a/b.",
                "README",
                &["Documentation/process/coding-assistants.rst"],
            ),
            // Not a footnote, a link inside a definition, a path out of the
            // repository or a cut `<a b>`.
            (
                "Text[^1].\n\n[^1]: Except on Sundays.\n[1]: [Roadmap and Status](ROADMAP.md)\n\
                 [new](../../issues/new) [x](<docs/a b.md>) [y](<docs/c.md>)",
                ".github/CONTRIBUTING.md",
                &[".github/ROADMAP.md", ".github/docs/c.md"],
            ),
        ];
        let known = [
            "docs/z.md",
            "docs/AI Policy.md",
            "SubmittingPatches",
            "docs/AGENT_POLICY.md",
            "docs/devel/llm-usage.rst",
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
        /// The directories; a folder's `object` is served only when read.
        listing: Value,
        /// (repository name, path, object); the object `"error"` fails the request.
        files: Vec<(&'static str, String, Value)>,
        queries: RefCell<Vec<String>>,
    }

    impl Fake {
        fn folder(&self, name: &str, path: &str) -> Option<Value> {
            let source = if name == ".github" {
                "org"
            } else {
                "repository"
            };
            let (dir, folder) = path.rsplit_once('/').unwrap_or(("", path));
            let (alias, _) = POLICY_DIRS.iter().find(|(_, d)| *d == dir)?;
            entries(&self.listing[source][alias])
                .find(|e| e["name"] == folder)
                .map(|e| e["object"].clone())
        }
    }

    impl Api for Fake {
        fn rest_get(&self, _path: &str, _params: &[(&str, String)]) -> Result<Value> {
            bail!("no REST here")
        }
        fn graphql(&self, query: &str, _vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            self.queries.borrow_mut().push(query.to_owned());
            if query.contains("nameWithOwner") {
                let mut listing = self.listing.clone();
                for source in ["repository", "org"] {
                    for (alias, _) in POLICY_DIRS {
                        let list = listing[source][alias]["entries"].as_array_mut();
                        for entry in list.into_iter().flatten() {
                            entry["object"] = Value::Null;
                        }
                    }
                }
                return Ok((listing, Vec::new()));
            }
            let mut errors = Vec::new();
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
                    .map(|f| f.2.clone())
                    .or_else(|| self.folder(name, path))
                    .unwrap_or_default();
                if object == "error" {
                    errors.push(GraphqlError {
                        field: Some(format!("f{}", k - 1)),
                        kind: None,
                        message: format!("{path}: timeout"),
                    });
                }
                data.insert(format!("f{}", k - 1), json!({ "object": object }));
            }
            Ok((Value::Object(data), errors))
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
        let extra: Vec<PolicyPath> = extra
            .iter()
            .map(|p| PolicyPath::Path(normalize(p)))
            .collect();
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
    fn explicit_paths_read_parent_modes_in_the_blob_batch() {
        let api = fake(
            listing(vec![blob("README.md")], vec![], vec![]),
            &[
                (
                    "crates/foo",
                    json!({"entries":[symlink("AGENTS.md"), blob("guide.md")]}),
                ),
                ("crates/foo/AGENTS.md", text("../../README.md")),
                ("crates/foo/guide.md", text("The guide.")),
                ("README.md", text("# Project")),
            ],
        );
        let out = run(&api, &["crates/foo/AGENTS.md", "crates/foo/guide.md"]);
        assert_eq!(out["files"][0]["symlink_to"], "README.md");
        assert_eq!(out["files"][1]["text"], "The guide.");
        assert_eq!(out["not_read"], json!(["README.md"]));
        assert_eq!(api.queries.borrow().len(), 2);
        assert_eq!(
            api.queries.borrow()[1]
                .matches(r#""HEAD:crates/foo""#)
                .count(),
            1
        );
        let out = run(&api, &["crates/foo/AGENTS.md", "README.md"]);
        assert_eq!(out["not_read"], json!([]));
    }

    #[test]
    fn file_urls_at_another_ref_are_paths_only_when_listed() {
        let links = |url: &str, known: &[&str]| links_of(url, "CONTRIBUTING.md", known);
        let tag = "https://github.com/o/r/blob/v1/docs/AI.md";
        assert_eq!(links(tag, &["docs/AI.md"]), ["docs/AI.md"]);
        assert_eq!(links(tag, &[]), [tag]);
        // Never taken for a listed file of the same name.
        for url in [
            "https://github.com/o/r/blob/release/1.0/docs/AI.md",
            "https://github.com/o/r/blob/v1/gone/docs/AI.md",
        ] {
            assert_eq!(links(url, &["docs/AI.md", "AI.md"]), [url]);
        }
        // At HEAD the path is certain, listed or not.
        for git_ref in ["HEAD", "main"] {
            let url = format!("https://github.com/o/r/blob/{git_ref}/crates/x/AGENTS.md#L3");
            assert_eq!(links(&url, &[]), ["crates/x/AGENTS.md"]);
        }
        // `--path crates/x/AI#guide.md` would drop the part after the `#`.
        let hash = "https://github.com/o/r/blob/main/crates/x/AI%23guide.md";
        assert_eq!(links(hash, &[]), [hash]);
    }

    fn run_urls(api: &Fake, extra: &[&str]) -> Vec<Value> {
        let repo: Repo = "o/r".parse().unwrap();
        let extra: Vec<PolicyPath> = extra
            .iter()
            .map(|p| PolicyPath::parse(p, &repo).unwrap())
            .collect();
        let out = policy_files(api, &repo, &extra).unwrap();
        out["files"].as_array().unwrap().clone()
    }

    #[test]
    fn a_url_is_never_answered_with_another_file() {
        let nested = "crates/foo/AGENTS.md";
        let api = |files: &[(&str, Value)]| {
            let mut listing = listing(
                vec![blob("AGENTS.md"), folder("crates", vec![])],
                vec![],
                vec![],
            );
            listing["repository"]["defaultBranchRef"] = json!({ "name": "main" });
            fake(listing, files)
        };
        let url = |tail: &str| format!("https://github.com/o/r/blob/{tail}");

        let there = api(&[("AGENTS.md", text("ROOT")), (nested, text("FOO"))]);
        let files = run_urls(&there, &[&url("v1.2.3/crates/foo/AGENTS.md")]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["path"], nested);
        assert_eq!(files[0]["text"], "FOO");
        assert_eq!(files[0]["ref_ignored"], "v1.2.3");

        // Gone at HEAD, its top folder still there or not, or a ref with a
        // slash: the listed AGENTS.md is named, and neither read nor returned.
        for (tail, path, git_ref) in [
            ("v1.2.3/crates/foo/AGENTS.md", nested, "v1.2.3"),
            ("v1.2.3/gone/AGENTS.md", "gone/AGENTS.md", "v1.2.3"),
            ("release/1.0/AGENTS.md", "1.0/AGENTS.md", "release"),
        ] {
            let gone = api(&[("AGENTS.md", text("ROOT"))]);
            let files = run_urls(&gone, &[&url(tail)]);
            assert_eq!(files.len(), 1, "{files:?}");
            assert_eq!(files[0]["missing"], true);
            assert_eq!(files[0]["path"], path);
            assert_eq!(files[0]["from_url"], url(tail));
            assert_eq!(files[0]["ref_ignored"], git_ref);
            let note = files[0]["note"].as_str().unwrap();
            assert!(note.contains("may mean AGENTS.md"), "{note}");
            let queries = gone.queries.borrow();
            assert_eq!(queries.len(), 2);
            assert!(queries[1].contains(&format!("\"HEAD:{path}\"")));
            assert!(!queries[1].contains("\"HEAD:AGENTS.md\""));
        }

        // The same path asked for by name as well is still answered.
        let gone = api(&[("AGENTS.md", text("ROOT"))]);
        let files = run_urls(&gone, &[nested, &url("v1.2.3/crates/foo/AGENTS.md")]);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0]["path"], nested);
        assert_eq!(files[0]["missing"], true);
    }

    #[test]
    fn owner_wide_file_urls_stay_as_written_and_links_are_listed_once() {
        let folder = "https://github.com/o/.github/tree/HEAD/docs#scope";
        let rules = "https://github.com/o/r/blob/v1/crates/rules.md";
        let mut data = listing(vec![blob("CONTRIBUTING.md")], vec![], vec![]);
        data["org"] = json!({ "root": { "entries": [blob("AI_POLICY.md")] } });
        let api = Fake {
            listing: data,
            files: vec![
                ("r", "CONTRIBUTING.md".to_owned(), text(rules)),
                (
                    ".github",
                    "AI_POLICY.md".to_owned(),
                    text(&format!("{folder} {rules}")),
                ),
            ],
            queries: RefCell::new(Vec::new()),
        };
        assert_eq!(run(&api, &[])["links"], json!([rules, folder]));
    }

    #[test]
    fn symlink_to_a_readme_without_sections_names_it() {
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
        // The target and its headings are named; `--path README.md` reads it.
        let out = run(&api, &[]);
        assert_eq!(
            out["files"],
            json!([{ "source": "o/r", "path": "AGENTS.md", "symlink_to": "README.md" }])
        );
        assert_eq!(out["readme_headings"], json!(["T"]));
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
    fn a_copy_of_a_file_keeps_the_links_from_where_it_is() {
        let api = fake(
            listing(
                vec![blob("CONTRIBUTING.md")],
                vec![],
                vec![blob("CONTRIBUTING.md")],
            ),
            &[
                ("CONTRIBUTING.md", text("[rules](./rules.md)")),
                ("docs/CONTRIBUTING.md", text("[rules](./rules.md)")),
            ],
        );
        let out = run(&api, &[]);
        assert_eq!(out["files"][1]["same_as"], "CONTRIBUTING.md", "{out}");
        assert_eq!(out["links"], json!(["rules.md", "docs/rules.md"]));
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
        // Listed flat, then one request for the folders looked into only.
        let queries = api.queries.borrow();
        assert_eq!(queries.len(), 3);
        assert!(!queries[0].contains("object {"));
        for (folder, listed) in [
            (".github/PULL_REQUEST_TEMPLATE", true),
            ("docs/contributing", true),
            ("docs/devel", true),
            ("src", false),
            (".github/workflows", false),
            ("docs/.agents", false),
        ] {
            assert_eq!(
                queries[1].contains(&format!("\"HEAD:{folder}\"")),
                listed,
                "{folder}"
            );
        }
        assert!(!queries[2].contains("src/AGENTS.md"));
    }

    #[test]
    fn lists_folders_only_when_there_are_some_and_fails_with_them() {
        let api = fake(listing(vec![blob("CONTRIBUTING.md")], vec![], vec![]), &[]);
        run(&api, &[]);
        assert_eq!(api.queries.borrow().len(), 2);
        let api = fake(
            listing(
                vec![],
                vec![folder("PULL_REQUEST_TEMPLATE", vec![])],
                vec![],
            ),
            &[(".github/PULL_REQUEST_TEMPLATE", json!("error"))],
        );
        let error = policy_files(&api, &"o/r".parse().unwrap(), &[]).unwrap_err();
        assert!(
            error.to_string().contains("listing policy folders failed"),
            "{error}"
        );
    }

    #[test]
    fn product_docs_do_not_crowd_out_the_contributing_guide() {
        // pydantic-ai: CONTRIBUTING.md -> docs/contributing.md among AI product docs.
        let mut docs: Vec<Value> = [
            "agent.md",
            "agents.md",
            "running_agents.md",
            "llms-full.txt",
            "PASSWORD_AGENTS.md",
            "AGENTS.md",
            "ai-usage.md",
            "contributing.md",
        ]
        .iter()
        .map(|n| blob(n))
        .collect();
        docs.extend((0..12).map(|i| blob(&format!("ai-guidelines-{i}.md"))));
        let api = fake(
            listing(
                vec![symlink("CONTRIBUTING.md"), blob("AGENTS.md")],
                vec![blob("pull_request_template.md")],
                docs,
            ),
            &[
                ("CONTRIBUTING.md", text("docs/contributing.md")),
                ("docs/contributing.md", text("How to contribute")),
            ],
        );
        let out = run(&api, &[]);
        let read = &api.queries.borrow()[1];
        for path in [
            "CONTRIBUTING.md",
            ".github/pull_request_template.md",
            "docs/contributing.md",
            "docs/AGENTS.md",
            "docs/ai-usage.md",
        ] {
            assert!(read.contains(&format!("\"HEAD:{path}\"")), "{path}");
        }
        for path in [
            "agent.md",
            "agents.md",
            "running_agents.md",
            "llms-full",
            "PASSWORD",
        ] {
            assert!(!read.contains(&format!("\"HEAD:docs/{path}")), "{path}");
        }
        assert_eq!(paths(&out), ["CONTRIBUTING.md", "docs/contributing.md"]);
        assert_eq!(out["files"][0]["symlink_to"], "docs/contributing.md");
        assert!(!out["not_read"]
            .as_array()
            .unwrap()
            .contains(&json!("docs/contributing.md")));
    }

    #[test]
    fn reads_at_most_twelve_files_and_names_the_rest() {
        let mut docs: Vec<Value> = vec![blob("ai-policy.md"), blob("AGENTS.md")];
        docs.extend((0..8).map(|i| blob(&format!("contributing-{i}.md"))));
        let root = vec![blob("CONTRIBUTING.md"), blob("AGENTS.md")];
        let github = vec![
            blob("pull_request_template.md"),
            folder(
                "PULL_REQUEST_TEMPLATE",
                vec![blob("a.md"), blob("b.md"), blob("c.md"), blob("d.md")],
            ),
        ];
        let api = fake(listing(root, github, docs), &[]);
        let out = run(&api, &[]);
        let read = api.queries.borrow()[2]
            .matches("object(expression:")
            .count();
        assert_eq!(read, 12);
        let not_read: Vec<&str> = out["not_read"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        // Root first; at one depth contributing guides and PR templates,
        // then AI files, then the rest, in listing order.
        assert_eq!(
            not_read,
            [
                "docs/AGENTS.md",
                ".github/PULL_REQUEST_TEMPLATE/a.md",
                ".github/PULL_REQUEST_TEMPLATE/b.md",
                ".github/PULL_REQUEST_TEMPLATE/c.md",
                ".github/PULL_REQUEST_TEMPLATE/d.md",
            ]
        );
        assert!(api.queries.borrow()[2].contains("HEAD:docs/ai-policy.md"));
        // Unread policy files are not reported missing.
        assert!(out["files"].as_array().unwrap().is_empty());

        // Asked for by path: that file alone, whatever the bound, and a
        // missing one says so.
        let out = run(&api, &["docs/contributing-7.md"]);
        assert_eq!(
            api.queries.borrow()[5]
                .matches("object(expression:")
                .count(),
            1
        );
        assert_eq!(
            out["files"],
            json!([{ "source": "o/r", "path": "docs/contributing-7.md", "missing": true }])
        );
        assert_eq!(out["not_read"], json!([]));
        assert_eq!(out["searched"], "only the paths asked for with --path");
    }

    #[test]
    fn reports_skipped_folders_and_the_other_docs_limit() {
        for n in [30, 35] {
            let mut root: Vec<Value> = (0..n).map(|i| blob(&format!("guide-{i}.md"))).collect();
            root.extend((0..14).map(|i| folder(&format!("contributing-{i}"), vec![])));
            let api = fake(listing(root, vec![], vec![]), &[]);
            let out = run(&api, &[]);
            assert_eq!(
                out["not_read"],
                json!(["contributing-12/", "contributing-13/"])
            );
            assert_eq!(out["other_docs"].as_array().unwrap().len(), 30);
            assert_eq!(out["other_docs_truncated"], n > 30);
        }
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
            api.queries.borrow()[2]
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
                ("docs/#1 x.md", text("spec")),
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
                "./docs/x.md",
                "/docs/x.md",
                // The caller cuts a written `#anchor`; here `#` is in the name.
                "docs/#1 x.md",
                "docs/",
                "logo.bin",
                "gone.md",
            ],
        );
        assert_eq!(
            out["files"],
            json!([
                { "source": "o/r", "path": "docs/x.md", "section": null, "file_bytes": 5, "truncated": false, "text": "rules" },
                { "source": "o/r", "path": "docs/#1 x.md", "section": null, "file_bytes": 4, "truncated": false, "text": "spec" },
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
        data["org"] = json!({ "root": null, "github": { "entries": [blob("CONTRIBUTING.md"), blob("GOVERNANCE.md")] } });
        let api = Fake {
            listing: data,
            files: vec![(
                ".github",
                ".github/CONTRIBUTING.md".to_owned(),
                text(
                    "[ai](./AI.md) [c](./C%23%20AI.md) https://github.com/o/r/blob/main/docs/AI.md",
                ),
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
                "https://github.com/o/.github/blob/HEAD/.github/C%23%20AI.md",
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
                "BUILDING.md",
                "https://github.com/o/.github/blob/HEAD/.github/GOVERNANCE.md"
            ])
        );
    }

    #[test]
    fn links_are_ordered_and_capped() {
        let many: String = (0..45).map(|i| format!("https://x.org/{i} ")).collect();
        let mut listing = listing(
            vec![blob("CONTRIBUTING.md"), blob("AGENTS.md")],
            vec![],
            vec![],
        );
        listing["repository"]["defaultBranchRef"] = json!({ "name": "main" });
        let own = "https://github.com/o/r/blob";
        let api = fake(
            listing,
            &[
                (
                    "CONTRIBUTING.md",
                    text(&format!(
                        "{many} [a](AGENTS.md) [d](docs/a.md) {own}/main/AGENTS.md#x \
                         {own}/main/crates/c.md {own}/v1/crates/d.md"
                    )),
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
        // The repository's files, then other URLs, each in reading order;
        // never a file already read.
        assert_eq!(
            links[..5],
            [
                json!("docs/a.md"),
                json!("crates/c.md"),
                json!(format!("{own}/v1/crates/d.md")),
                json!("docs/b.md"),
                json!("https://x.org/0"),
            ]
        );
        assert!(!links.iter().any(|l| l.as_str().unwrap().contains("AGENTS")));
    }

    #[test]
    fn policy_reads_asciidoc_and_org_sections_outside_blocks() {
        for (path, title, section, next) in [
            (
                "README.adoc",
                "= Project",
                "== AI policy\n----\n== Example\n----\nNo AI PRs.",
                "== License",
            ),
            (
                "README.asciidoc",
                "= Project",
                "== AI policy\n====\n== Example\n====",
                "== License",
            ),
            (
                "README.adoc",
                "Project\n=======",
                "AI policy\n---------\nNo AI PRs.",
                "License\n-------",
            ),
            (
                "README.adoc",
                "= Project",
                "== AI policy\n////\n== Hidden\n////\n.Demo\n----\n== Code\n----\nNo AI PRs.",
                "== License",
            ),
            // The line above a listing is as long as its delimiter: not a title.
            (
                "README.adoc",
                "= Project",
                "== AI policy\nTo build it\nrun:\n----\nmake\n----\n* foo\n----\nx\n----\nNo AI PRs.",
                "== License",
            ),
            // So is Markdown's fenced code: its comments are not headings.
            (
                "README.adoc",
                "= Project",
                "== AI policy\n```sh\n# Setup\nmake\n```\n```x``` is inline.\n\n```\n== Code\n```\nNo AI PRs.",
                "== License",
            ),
            // Markdown-style headings are AsciiDoc too.
            (
                "README.adoc",
                "# Project",
                "## AI policy\nNo AI PRs.",
                "== License",
            ),
            (
                "README.org",
                "* Project",
                "** AI policy\n#+begin_SRC text\n* Example\n#+END_src\nNo AI PRs.",
                "** License",
            ),
        ] {
            let full = format!("{title}\n{section}\n{next}\nMIT");
            let api = fake(
                listing(vec![blob(path)], vec![], vec![]),
                &[(path, text(&full))],
            );
            let out = run(&api, &[]);
            assert_eq!(
                out["readme_headings"],
                json!(["Project", "AI policy", "License"])
            );
            assert_eq!(out["files"][0]["section"], "AI policy");
            assert_eq!(out["files"][0]["text"], section);
        }
    }

    #[test]
    fn policy_names_nonempty_readmes_with_no_recognised_heading() {
        for (path, content) in [
            ("README.textile", "h1. Project"),
            ("README.md", "Read CONTRIBUTING.md."),
        ] {
            let api = fake(
                listing(vec![blob(path)], vec![], vec![]),
                &[(path, text(content))],
            );
            let out = run(&api, &[]);
            assert_eq!(out["files"], json!([]));
            assert_eq!(out["not_read"], json!([path]));
            let out = run(&api, &[path]);
            assert_eq!(out["files"][0]["text"], content);
            assert_eq!(out["not_read"], json!([]));
        }
    }

    #[test]
    fn readme_without_rules_still_lists_its_headings() {
        // systemd: `README` and `README.md`; the one with an extension is read.
        let api = fake(
            listing(
                vec![blob("README"), blob("README.cross"), blob("readme.rst")],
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
