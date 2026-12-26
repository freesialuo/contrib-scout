//! A bounded sample of PR activity. File paths describe the PR as a whole,
//! not which lines a reviewer inspected or who owns them.
use super::{is_bot, is_maintainer, not_found, Api, Repo};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::ops::RangeInclusive;

const QUERY: &str = r#"
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 30, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage }
      nodes {
        author { login __typename } authorAssociation createdAt updatedAt url
        files(first: 20) { pageInfo { hasNextPage } nodes { path } }
        reviews(last: 10) {
          pageInfo { hasPreviousPage }
          nodes { author { login __typename } authorAssociation submittedAt state url }
        }
      }
    }
    githubOwners: object(expression: "HEAD:.github/CODEOWNERS") { ... on Blob { text isTruncated } }
    rootOwners: object(expression: "HEAD:CODEOWNERS") { ... on Blob { text isTruncated } }
    docsOwners: object(expression: "HEAD:docs/CODEOWNERS") { ... on Blob { text isTruncated } }
  }
}"#;

/// Keep the first file in GitHub's search order, as written. Later patterns
/// can override earlier ones and team membership or permissions are unknown.
fn codeowners(repository: &Value, repo: &Repo) -> Value {
    for (field, path) in [
        ("githubOwners", ".github/CODEOWNERS"),
        ("rootOwners", "CODEOWNERS"),
        ("docsOwners", "docs/CODEOWNERS"),
    ] {
        let Some(blob) = repository.get(field) else {
            return json!({"status":"unavailable"});
        };
        if blob.is_null() {
            continue;
        }
        let url = format!("https://github.com/{repo}/blob/HEAD/{path}");
        let (Some(text), Some(cut)) = (blob["text"].as_str(), blob["isTruncated"].as_bool()) else {
            return json!({"status":"unavailable", "path":path, "url":url});
        };
        let prefix: String = text.chars().take(20_000).collect();
        let clipped = prefix.len() < text.len();
        return json!({"status":"found", "path":path, "url":url, "text":prefix, "truncated":cut || clipped});
    }
    json!({"status":"not_found"})
}

fn field<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item[key].as_str().filter(|s| !s.is_empty())
}

/// A missing field is different from a known bot, outsider or old event.
fn event(
    item: &Value,
    review: bool,
    window: &RangeInclusive<DateTime<Utc>>,
) -> Result<Option<Value>> {
    if review && field(item, "state").context("missing review state")? == "PENDING" {
        return Ok(None);
    }
    let (kind, time) = if review {
        ("review", "submittedAt")
    } else {
        ("pull_request", "createdAt")
    };
    let at = field(item, time)
        .context("missing activity time")?
        .parse::<DateTime<Utc>>()?;
    let url = field(item, "url").context("missing activity link")?;
    let association = field(item, "authorAssociation").context("missing association")?;
    let author = item.get("author").context("missing author")?;
    if author.is_null() {
        return Ok(None);
    }
    let actor = field(author, "__typename").context("missing actor type")?;
    let author = field(author, "login").context("unknown author")?;
    if !window.contains(&at) || !is_maintainer(item) || is_bot(item) || actor != "User" {
        return Ok(None);
    }
    let mut out = json!({"kind":kind,"author":author,"association":association,"url":url,"at":at});
    if review {
        out["state"] = item["state"].clone();
    }
    Ok(Some(out))
}

pub(crate) fn read(api: &dyn Api, repo: &Repo, now: DateTime<Utc>) -> Result<Value> {
    let (data, errors) = api.graphql(QUERY, &json!({"owner":repo.owner, "name":repo.name}))?;
    not_found(&data, &errors, repo)?;
    let repository = &data["repository"];
    let pulls = &repository["pullRequests"];
    let nodes = pulls["nodes"].as_array().context("missing pull requests")?;
    let more_prs = pulls["pageInfo"]["hasNextPage"]
        .as_bool()
        .context("missing PR page info")?;
    // GraphqlError only retains the top-level path. With errors, a null
    // object may mean access denied rather than "no file here".
    let owners = if errors.is_empty() {
        codeowners(repository, repo)
    } else {
        json!({"status":"unavailable"})
    };
    let window = (now - Duration::days(30))..=now;
    let mut activity = Vec::new();
    let mut reviews_cut = false;
    let mut files_cut = false;
    let mut unavailable = BTreeSet::new();
    // Older PRs cannot contain activity within the window once the last
    // update on this page predates it (the query is newest-update first).
    let prs_cut = more_prs
        && match nodes
            .get(29)
            .and_then(|pr| field(pr, "updatedAt"))
            .and_then(|time| time.parse::<DateTime<Utc>>().ok())
        {
            Some(last_update) => last_update >= *window.start(),
            None => {
                unavailable.insert("activity");
                true
            }
        };
    if !errors.is_empty() {
        unavailable.insert("graphql");
    }
    if owners["status"] == "unavailable" {
        unavailable.insert("codeowners");
    }

    for pr in nodes {
        let files = &pr["files"];
        let reviews = &pr["reviews"];
        let more_files = files["pageInfo"]["hasNextPage"].as_bool();
        let more_reviews = reviews["pageInfo"]["hasPreviousPage"].as_bool();
        files_cut |= more_files == Some(true);
        reviews_cut |= more_reviews == Some(true);
        let paths = files["nodes"].as_array().and_then(|nodes| {
            nodes
                .iter()
                .map(|node| field(node, "path"))
                .collect::<Option<Vec<_>>>()
        });
        let submitted = reviews["nodes"].as_array();
        if paths.is_none() || more_files.is_none() {
            unavailable.insert("files");
        }
        if submitted.is_none() || more_reviews.is_none() {
            unavailable.insert("reviews");
        }
        let mut record = |item, review| match event(item, review, &window) {
            Ok(Some(mut evidence)) => {
                evidence["pr_url"] = pr["url"].clone();
                evidence["inferred_paths"] = json!(paths);
                evidence["paths_truncated"] = json!(more_files);
                activity.push(evidence);
            }
            Ok(None) => (),
            Err(_) => {
                unavailable.insert("activity");
            }
        };
        record(pr, false);
        for review in submitted.into_iter().flatten() {
            record(review, true);
        }
    }
    let truncated = prs_cut || reviews_cut || files_cut || owners["truncated"] == true;
    Ok(json!({
        "repo":repo, "since":window.start(), "until":now,
        "partial":!unavailable.is_empty(), "complete":unavailable.is_empty() && !truncated, "truncated":truncated,
        "coverage":{
            "unavailable":unavailable,
            "pull_requests_scanned":nodes.len(), "pull_requests_truncated":prs_cut,
            "reviews_truncated":reviews_cut, "files_truncated":files_cut,
            "sample":"30 most recently updated PRs, last 10 reviews and first 20 changed files per PR"
        },
        "activity":activity, "codeowners":owners,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::{split_graphql, GraphqlError};
    use std::cell::Cell;

    const NOW: &str = "2026-05-31T00:00:00Z";
    const SINCE: &str = "2026-05-01T00:00:00Z";
    const PR: &str = "https://github.com/o/r/pull/8";
    const REVIEW: &str = "https://github.com/o/r/pull/8#pullrequestreview-9";

    struct Fixture(Cell<Option<Value>>);

    impl Api for Fixture {
        fn rest_get(&self, _: &str, _: &[(&str, String)]) -> Result<Value> {
            panic!("unexpected REST call")
        }
        fn graphql(&self, query: &str, vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            assert_eq!(vars, &json!({"owner":"o","name":"r"}));
            for field in [
                "pullRequests(first: 30",
                "UPDATED_AT",
                "reviews(last: 10",
                "files(first: 20",
                "submittedAt",
                "authorAssociation",
                "updatedAt",
                "HEAD:.github/CODEOWNERS",
            ] {
                assert!(query.contains(field), "query missing {field}");
            }
            split_graphql(self.0.take().expect("more than one query"))
        }
    }

    fn run(data: Value) -> Result<Value> {
        read(
            &Fixture(Cell::new(Some(data))),
            &"o/r".parse()?,
            NOW.parse()?,
        )
    }

    fn review(login: &str, association: &str, at: &str) -> Value {
        json!({"author":{"login":login,"__typename":"User"}, "authorAssociation":association,
               "submittedAt":at, "state":"COMMENTED", "url":REVIEW})
    }

    fn sample(reviews: Vec<Value>) -> Value {
        json!({"data":{"repository":{
            "githubOwners":null,"rootOwners":null,"docsOwners":null,
            "pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[{
                "createdAt":SINCE, "url":PR, "author":{"login":"a","__typename":"User"},
                "authorAssociation":"OWNER",
                "reviews":{"pageInfo":{"hasPreviousPage":false},"nodes":reviews},
                "files":{"pageInfo":{"hasNextPage":false},"nodes":[{"path":"ui/view.rs"}]}
            }]}
        }}})
    }

    #[test]
    fn distinguishes_pr_paths_from_default_branch_declarations() {
        let mut data = sample(vec![review("b", "COLLABORATOR", NOW)]);
        let repo = &mut data["data"]["repository"];
        repo["rootOwners"] = json!({"text":"* @unused", "isTruncated":false});
        repo["githubOwners"] = json!({"text":"/ui/ @o/team\n/ui/private/", "isTruncated":false});
        let out = run(data).unwrap();
        assert_eq!(out["since"], SINCE);
        assert_eq!(out["until"], NOW);
        assert_eq!(out["complete"], true);
        assert_eq!(out["truncated"], false);
        assert_eq!(
            out["codeowners"]["url"],
            "https://github.com/o/r/blob/HEAD/.github/CODEOWNERS"
        );
        assert_eq!(out["codeowners"]["text"], "/ui/ @o/team\n/ui/private/");
        let events = out["activity"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "pull_request");
        assert_eq!(events[0]["url"], PR);
        assert_eq!(events[0]["author"], "a");
        assert_eq!(events[0]["association"], "OWNER");
        assert_eq!(events[0]["at"], SINCE);
        assert_eq!(events[1]["kind"], "review");
        assert_eq!(events[1]["author"], "b");
        assert_eq!(events[1]["url"], REVIEW);
        assert_eq!(events[1]["association"], "COLLABORATOR");
        assert_eq!(events[1]["at"], NOW);
        assert_eq!(events[1]["pr_url"], PR);
        assert_eq!(events[1]["inferred_paths"], json!(["ui/view.rs"]));
    }

    #[test]
    fn only_submitted_in_window_by_human_maintainers_even_on_old_prs() {
        let mut app = review("app", "OWNER", NOW);
        app["author"]["__typename"] = json!("Bot");
        let pending = json!({"submittedAt":null,"state":"PENDING"});
        let mut data = sample(vec![
            app,
            pending,
            review("ci-robot", "MEMBER", NOW),
            review("guest", "CONTRIBUTOR", NOW),
            review("late", "OWNER", "2026-05-31T00:00:01Z"),
            review("early", "OWNER", "2026-04-30T23:59:59Z"),
            review("sam", "MEMBER", "2026-05-10T00:00:00Z"),
        ]);
        data["data"]["repository"]["pullRequests"]["nodes"][0]["createdAt"] =
            json!("2025-01-01T00:00:00Z");
        let out = run(data).unwrap();
        assert_eq!(out["activity"].as_array().unwrap().len(), 1);
        assert_eq!(out["activity"][0]["author"], "sam");
        assert_eq!(out["codeowners"]["status"], "not_found");
        assert_eq!(out["complete"], true);
    }

    #[test]
    fn each_limit_independently_marks_partial_evidence() {
        for pointer in [
            "/pullRequests/pageInfo/hasNextPage",
            "/pullRequests/nodes/0/reviews/pageInfo/hasPreviousPage",
            "/pullRequests/nodes/0/files/pageInfo/hasNextPage",
            "/docsOwners/isTruncated",
        ] {
            let mut data = sample(vec![]);
            let repo = &mut data["data"]["repository"];
            repo["docsOwners"] = json!({"text":"* @a", "isTruncated":false});
            *repo.pointer_mut(pointer).unwrap() = json!(true);
            let out = run(data).unwrap();
            assert_eq!(out["truncated"], true, "{pointer}");
            assert_eq!(out["complete"], false, "{pointer}");
            assert_eq!(out["activity"][0]["url"], PR);
        }
    }

    #[test]
    fn last_pr_update_bounds_activity_coverage() {
        for (updated, cut, partial) in [
            (json!(SINCE), true, false),
            (json!("2026-04-30T23:59:59Z"), false, false),
            (Value::Null, true, true),
        ] {
            let mut data = sample(vec![]);
            let pulls = &mut data["data"]["repository"]["pullRequests"];
            let mut pr = pulls["nodes"][0].clone();
            pr["updatedAt"] = json!(NOW);
            let mut nodes = vec![pr; 30];
            nodes[29]["updatedAt"] = updated;
            pulls["nodes"] = nodes.into();
            pulls["pageInfo"]["hasNextPage"] = json!(true);
            let out = run(data).unwrap();
            assert_eq!(out["coverage"]["pull_requests_truncated"], cut);
            assert_eq!(out["partial"], partial);
            assert_eq!(out["complete"], !cut && !partial);
        }
    }

    #[test]
    fn unavailable_evidence_does_not_mask_valid_events_or_look_complete() {
        let mut data = sample(vec![review("b", "MEMBER", NOW)]);
        data["errors"] = json!([{"message":"forbidden","path":["repository","githubOwners"]}]);
        let out = run(data).unwrap();
        assert_eq!(out["codeowners"]["status"], "unavailable");
        assert_eq!(out["activity"][1]["url"], REVIEW);
        assert_eq!(out["complete"], false);
        let mut data = sample(vec![review("b", "MEMBER", NOW)]);
        let pr = &mut data["data"]["repository"]["pullRequests"]["nodes"][0];
        pr["files"] = Value::Null;
        let out = run(data).unwrap();
        assert_eq!(out["activity"].as_array().unwrap().len(), 2);
        assert_eq!(out["activity"][0]["inferred_paths"], Value::Null);
        assert_eq!(out["coverage"]["unavailable"], json!(["files"]));
        assert_eq!(out["complete"], false);
    }

    #[test]
    fn deleted_authors_are_skipped_without_losing_coverage() {
        let mut deleted_review = review("former", "MEMBER", NOW);
        deleted_review["author"] = Value::Null;
        let mut data = sample(vec![deleted_review, review("b", "MEMBER", NOW)]);
        data["data"]["repository"]["pullRequests"]["nodes"][0]["author"] = Value::Null;
        let out = run(data).unwrap();
        assert_eq!(out["activity"].as_array().unwrap().len(), 1);
        assert_eq!(out["activity"][0]["author"], "b");
        assert_eq!(out["coverage"]["unavailable"], json!([]));
        assert_eq!(out["complete"], true);
    }

    #[test]
    fn missing_author_marks_activity_unavailable() {
        let mut data = sample(vec![]);
        let pr = &mut data["data"]["repository"]["pullRequests"]["nodes"][0];
        pr.as_object_mut().unwrap().remove("author");
        let out = run(data).unwrap();
        assert_eq!(out["coverage"]["unavailable"], json!(["activity"]));
        assert_eq!(out["complete"], false);
    }

    #[test]
    fn clipped_codeowners_keeps_a_verbatim_utf8_prefix() {
        let mut data = sample(vec![]);
        let text = "文".repeat(20_001);
        data["data"]["repository"]["rootOwners"] = json!({"text":text,"isTruncated":false});
        let out = run(data).unwrap();
        assert_eq!(out["complete"], false);
        assert_eq!(out["codeowners"]["truncated"], true);
        let prefix = out["codeowners"]["text"].as_str().unwrap();
        assert_eq!(prefix.chars().count(), 20_000);
        assert!(text.starts_with(prefix));
    }

    #[test]
    fn malformed_responses_never_look_complete() {
        assert!(run(json!({"data":{"repository":{}}})).is_err());
        for pointer in [
            "/createdAt",
            "/url",
            "/author/login",
            "/author/__typename",
            "/authorAssociation",
            "/files/nodes/0/path",
            "/reviews/pageInfo/hasPreviousPage",
            "/reviews/nodes/0/submittedAt",
        ] {
            let mut data = sample(vec![review("b", "MEMBER", NOW)]);
            let pr = &mut data["data"]["repository"]["pullRequests"]["nodes"][0];
            *pr.pointer_mut(pointer).unwrap() = Value::Null;
            assert!(
                !matches!(run(data),Ok(out) if out["complete"] == true),
                "{pointer}"
            );
        }
    }
}
