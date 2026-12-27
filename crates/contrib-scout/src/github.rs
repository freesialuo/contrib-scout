//! GitHub reads and their normalized JSON, including optional PR evidence.

pub(crate) mod activity;
pub(crate) mod counts;
pub(crate) mod history;
pub(crate) mod opinions;
pub(crate) mod policy;

use crate::gh::{Api, GraphqlError};
use crate::model::Repo;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// Open issues listed per repository (100 per request).
pub const MAX_ISSUES: usize = 1000;
/// Body excerpt kept per listed issue.
pub const EXCERPT_CHARS: usize = 280;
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

fn search_params(
    query: &str,
    limit: u32,
    page: u32,
    sort: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut params = vec![
        ("q", query.to_owned()),
        ("per_page", limit.to_string()),
        ("page", page.to_string()),
    ];
    if let Some(sort) = sort {
        params.push(("sort", sort.to_owned()));
    }
    params
}

pub fn search_repos(
    api: &dyn Api,
    query: &str,
    limit: u32,
    page: u32,
    sort: Option<&str>,
) -> Result<Value> {
    let body = api.rest_get(
        "search/repositories",
        &search_params(query, limit, page, sort),
    )?;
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

pub fn search_issues(
    api: &dyn Api,
    query: &str,
    limit: u32,
    page: u32,
    sort: Option<&str>,
) -> Result<Value> {
    let body = api.rest_get("search/issues", &search_params(query, limit, page, sort))?;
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

/// An optional listing must never turn a successful issue read into an
/// error. Leave all other errors to the usual issue checks.
fn take_listing(
    repo: &Repo,
    data: &Value,
    errors: &mut Vec<GraphqlError>,
    save: impl FnOnce(Value),
) {
    if let Ok(listing) = policy::listing(repo, data, errors) {
        save(listing);
    }
    errors.retain(|e| !matches!(e.field.as_deref(), Some("listing" | "org")));
}

/// Up to [`MAX_ISSUES`] open issues, most recently updated first. Save the
/// listing as soon as the first page arrives, before paging through the rest.
pub fn list_issues(api: &dyn Api, repo: &Repo, save: impl Fn(Value)) -> Result<Value> {
    let fields = format!(
        "repository(owner: $owner, name: $name) {{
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
          }}",
        fields = issue_fields()
    );
    let mut issues = Vec::new();
    // An issue updated while paging moves up and shows on two pages.
    let mut seen = std::collections::HashSet::new();
    let mut after = Value::Null;
    let mut head = None; // the repository as the first page saw it
    loop {
        let extra = if after.is_null() {
            policy::listing_fields(repo)
        } else {
            String::new()
        };
        let query = format!(
            "query($owner: String!, $name: String!, $after: String) {{ {fields} {extra} }}"
        );
        let variables = json!({ "owner": repo.owner, "name": repo.name, "after": after });
        let (data, mut errors) = api.graphql(&query, &variables)?;
        if after.is_null() {
            take_listing(repo, &data, &mut errors, &save);
        }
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
    let mut seen = std::collections::HashSet::new();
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
pub fn issue(api: &dyn Api, repo: &Repo, number: u64, save: impl FnOnce(Value)) -> Result<Value> {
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
          {listing}
        }}",
        listing = policy::listing_fields(repo),
        fields = issue_fields()
    );
    let variables = json!({ "owner": repo.owner, "name": repo.name, "number": number });
    let (data, mut errors) = api.graphql(&query, &variables)?;
    take_listing(repo, &data, &mut errors, save);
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

    fn issue(api: &dyn Api, repo: &Repo, number: u64) -> Result<Value> {
        super::issue(api, repo, number, |_| {})
    }

    fn list_issues(api: &dyn Api, repo: &Repo) -> Result<Value> {
        super::list_issues(api, repo, |_| {})
    }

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
            assert!(search_repos(&api, "q", 10, 1, None).is_err());
            assert!(search_issues(&api, "q", 10, 1, None).is_err());
        }
        let api = Fake::new([json!({"message": "API rate limit exceeded"})]);
        let error = search_repos(&api, "q", 10, 1, None).unwrap_err();
        assert!(error.to_string().contains("rate limit"), "{error}");
    }

    #[test]
    fn search_passes_incomplete() {
        let api = Fake::new([
            json!({"total_count": 1, "incomplete_results": true, "items": [{"full_name": "o/r"}]}),
            json!({"total_count": 0, "incomplete_results": false, "items": []}),
        ]);
        let out = search_repos(&api, "q", 10, 1, None).unwrap();
        assert_eq!(out["incomplete"], true);
        assert_eq!(out["items"][0]["repo"], "o/r");
        let out = search_issues(&api, "q", 10, 1, None).unwrap();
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
