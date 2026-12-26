//! One bounded enrichment query for the issues shown in a listing.
use super::{links_to_issue, Api, Repo};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(crate) const MAX_ISSUES: usize = 25;

pub(crate) fn read(api: &dyn Api, repo: &Repo, numbers: &[u64]) -> Result<Value> {
    if numbers.len() > MAX_ISSUES {
        bail!("too many issues for a PR count batch");
    }
    if numbers.is_empty() {
        return Ok(json!({"partial": false, "complete": true, "truncated": false, "counts": {}}));
    }
    let aliases: String = numbers
        .iter()
        .enumerate()
        .map(|(i, n)| format!("i{i}: issue(number: {n}) {{ ...History }}\n"))
        .collect();
    let query = format!(
        "query($owner: String!, $name: String!) {{
           repository(owner: $owner, name: $name) {{ {aliases} }}
         }}
         fragment History on Issue {{
           number url
           allLinks: closedByPullRequestsReferences(first: 10, includeClosedPrs: true) {{
             pageInfo {{ hasNextPage }}
             nodes {{ number state repository {{ nameWithOwner }} }}
           }}
           mentions: timelineItems(itemTypes: [CROSS_REFERENCED_EVENT], last: 10) {{
             pageInfo {{ hasPreviousPage }}
             nodes {{ ... on CrossReferencedEvent {{
               source {{ __typename ... on PullRequest {{
                 number state repository {{ nameWithOwner }} bodyHTML titleHTML
               }} }}
             }} }}
           }}
         }}"
    );
    let vars = json!({"owner": repo.owner, "name": repo.name});
    let (data, errors) = api.graphql(&query, &vars)?;
    let mut counts = json!({});
    let mut partial = false;
    let mut truncated = false;
    for (index, number) in numbers.iter().enumerate() {
        let issue = &data["repository"][format!("i{index}")];
        // Api preserves only the first path component ("repository"), so
        // a partial GraphQL answer cannot certify any individual zero.
        let (entry, row_partial) = count(issue, *number, !errors.is_empty());
        partial |= row_partial;
        truncated |= entry["truncated"] == true;
        counts[number.to_string()] = entry;
    }
    Ok(
        json!({"partial": partial, "complete": !partial && !truncated, "truncated": truncated, "counts": counts}),
    )
}

fn count(issue: &Value, number: u64, mut partial: bool) -> (Value, bool) {
    if issue["number"].as_u64() != Some(number) {
        return (
            json!({"count": null, "complete": false, "truncated": false}),
            true,
        );
    }
    let url = issue["url"].as_str().unwrap_or_default();
    partial |= url.is_empty();
    let mut attempts = HashSet::new();
    let mut open_or_merged = HashSet::new();
    let mut truncated = false;
    for (field, page, explicit) in [
        ("allLinks", "hasNextPage", true),
        ("mentions", "hasPreviousPage", false),
    ] {
        let connection = &issue[field];
        match connection["pageInfo"][page].as_bool() {
            Some(more) => truncated |= more,
            None => partial = true,
        }
        let Some(nodes) = connection["nodes"].as_array() else {
            partial = true;
            continue;
        };
        for node in nodes {
            let pr = if explicit {
                node
            } else {
                match node["source"]["__typename"].as_str() {
                    Some("Issue") => continue,
                    Some("PullRequest") => &node["source"],
                    _ => {
                        partial = true;
                        continue;
                    }
                }
            };
            let Some((repo, number, state)) = pr_identity(pr) else {
                partial = true;
                continue;
            };
            if !explicit {
                partial |= !pr["bodyHTML"].is_string() || !pr["titleHTML"].is_string();
            }
            if state != "CLOSED" {
                open_or_merged.insert((repo, number));
            } else if explicit
                || links_to_issue(&pr["bodyHTML"], url)
                || links_to_issue(&pr["titleHTML"], url)
            {
                attempts.insert((repo, number));
            }
        }
    }
    // Repeated reads in one response may disagree during a state change.
    let confirmed = attempts.difference(&open_or_merged).count();
    partial |= confirmed != attempts.len();
    let complete = !partial && !truncated;
    let count = (complete || confirmed > 0).then_some(confirmed);
    (
        json!({"count": count, "complete": complete, "truncated": truncated}),
        partial,
    )
}

fn pr_identity(pr: &Value) -> Option<(Repo, u64, &str)> {
    let repo = pr["repository"]["nameWithOwner"].as_str()?.parse().ok()?;
    let number = pr["number"].as_u64().filter(|&n| n > 0)?;
    let state = pr["state"]
        .as_str()
        .filter(|s| matches!(*s, "OPEN" | "CLOSED" | "MERGED"))?;
    Some((repo, number, state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::{split_graphql, GraphqlError};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        response: Value,
        queries: RefCell<Vec<String>>,
    }

    impl Api for Fake {
        fn graphql(&self, query: &str, vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            assert_eq!(vars, &json!({"owner": "maaend", "name": "maaend"}));
            self.queries.borrow_mut().push(query.to_owned());
            split_graphql(self.response.clone())
        }

        fn rest_get(&self, _: &str, _: &[(&str, String)]) -> Result<Value> {
            panic!("unexpected REST request")
        }
    }

    fn fake(issues: Vec<Value>) -> Fake {
        let mut repository = json!({});
        for (index, issue) in issues.into_iter().enumerate() {
            repository[format!("i{index}")] = issue;
        }
        Fake {
            response: json!({"data": {"repository": repository}}),
            ..Fake::default()
        }
    }

    fn repo() -> Repo {
        "MaaEnd/MaaEnd".parse().unwrap()
    }

    fn issue(number: u64, links: Vec<Value>, mentions: Vec<Value>) -> Value {
        json!({
            "number": number, "url": format!("https://github.com/MaaEnd/MaaEnd/issues/{number}"),
            "allLinks": {"nodes": links, "pageInfo": {"hasNextPage": false}},
            "mentions": {"nodes": mentions, "pageInfo": {"hasPreviousPage": false}}
        })
    }

    fn pr(number: u64, state: &str) -> Value {
        json!({"repository": {"nameWithOwner": "MaaEnd/MaaEnd"}, "number": number, "state": state})
    }

    fn mention(number: u64, body: &str, title: &str) -> Value {
        let mut source = pr(number, "CLOSED");
        source["__typename"] = json!("PullRequest");
        source["bodyHTML"] = json!(body);
        source["titleHTML"] = json!(title);
        json!({"source": source})
    }

    #[test]
    fn maaend_cross_references_need_a_current_link() {
        // Freeze the relationship, using CLOSED even for weak references so
        // an unrelated state change cannot make a false association pass.
        let mut bot = mention(
            7795,
            "<a href=\"https://github.com/MaaEnd/MaaEnd/issues/7659\">#7659</a>",
            "",
        );
        bot["actor"] = json!({"login": "triage[bot]"});
        let api = fake(vec![
            issue(5594, vec![], vec![mention(6879, "#5594", "")]),
            issue(7515, vec![], vec![bot.clone()]),
            issue(7659, vec![], vec![bot]),
            issue(7138, vec![pr(7334, "CLOSED")], vec![]),
        ]);
        let result = read(&api, &repo(), &[5594, 7515, 7659, 7138]).unwrap();
        assert_eq!(result["complete"], true);
        assert_eq!(result["truncated"], false);
        for (number, count) in [("5594", 0), ("7515", 0), ("7659", 1), ("7138", 1)] {
            assert_eq!(
                result["counts"][number],
                json!({"count": count, "complete": true, "truncated": false})
            );
        }
    }

    #[test]
    fn distinct_repo_and_number_across_explicit_body_and_title_links() {
        let link = "<a href=\"https://github.com/maaend/maaend/issues/42#ref\">42</a>";
        let mut fork = mention(1, "", link);
        fork["source"]["repository"]["nameWithOwner"] = json!("Fork/MaaEnd");
        let mut duplicate = mention(1, link, "");
        duplicate["source"]["repository"]["nameWithOwner"] = json!("maaend/MAAEND");
        let mut merged = mention(4, link, "");
        merged["source"]["state"] = json!("MERGED");
        let api = fake(vec![issue(
            42,
            vec![pr(1, "CLOSED"), pr(2, "MERGED"), pr(3, "OPEN")],
            vec![
                fork.clone(),
                duplicate,
                fork,
                merged,
                json!({"source":{"__typename":"Issue"}}),
            ],
        )]);
        let result = read(&api, &repo(), &[42]).unwrap();
        assert_eq!(result["counts"]["42"]["count"], 2);
        assert_eq!(result["complete"], true);
    }

    #[test]
    fn truncation_keeps_positive_lower_bounds_without_reporting_zero() {
        let mut early = issue(1, vec![pr(42, "CLOSED")], vec![]);
        early["allLinks"]["pageInfo"]["hasNextPage"] = json!(true);
        let mut late = issue(2, vec![], vec![]);
        late["mentions"]["pageInfo"]["hasPreviousPage"] = json!(true);
        let api = fake(vec![early, late, issue(3, vec![], vec![])]);
        let result = read(&api, &repo(), &[1, 2, 3]).unwrap();
        assert_eq!(result["partial"], false);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["complete"], false);
        assert_eq!(
            result["counts"]["1"],
            json!({"count":1, "complete":false, "truncated":true})
        );
        assert_eq!(
            result["counts"]["2"],
            json!({"count":null, "complete":false, "truncated":true})
        );
        assert_eq!(result["counts"]["3"]["complete"], true);
    }

    #[test]
    fn missing_mismatched_or_malformed_evidence_is_unknown() {
        let mut no_page = issue(2, vec![], vec![]);
        no_page["allLinks"]["pageInfo"] = Value::Null;
        let mut bad_pr = pr(4, "CLOSED");
        bad_pr["repository"] = Value::Null;
        let mut missing_html = mention(5, "", "");
        missing_html["source"]["titleHTML"] = Value::Null;
        let api = fake(vec![
            Value::Null,
            no_page,
            issue(33, vec![pr(1, "CLOSED")], vec![]),
            issue(4, vec![bad_pr], vec![]),
            issue(5, vec![], vec![missing_html]),
            issue(6, vec![pr(1, "UNKNOWN")], vec![]),
            issue(7, vec![], vec![Value::Null]),
        ]);
        let result = read(&api, &repo(), &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(result["partial"], true);
        assert_eq!(result["complete"], false);
        for number in 1..=8 {
            assert_eq!(
                result["counts"][number.to_string()],
                json!({"count":null, "complete":false, "truncated":false})
            );
        }
    }

    #[test]
    fn graphql_errors_prevent_a_complete_answer() {
        let mut api = fake(vec![issue(1, vec![pr(2, "CLOSED")], vec![])]);
        api.response["errors"] = json!([{"message":"incomplete", "path":["repository","i0"]}]);
        let result = read(&api, &repo(), &[1]).unwrap();
        assert_eq!(result["partial"], true);
        assert_eq!(result["complete"], false);
        assert_eq!(result["counts"]["1"]["complete"], false);
        assert_eq!(result["counts"]["1"]["count"], 1);
    }

    #[test]
    fn contradictory_states_are_not_confirmed_attempts() {
        let conflict = mention(
            1,
            "<a href=\"https://github.com/MaaEnd/MaaEnd/issues/42\">42</a>",
            "",
        );
        let api = fake(vec![issue(42, vec![pr(1, "MERGED")], vec![conflict])]);
        let result = read(&api, &repo(), &[42]).unwrap();
        assert_eq!(result["partial"], true);
        assert_eq!(
            result["counts"]["42"],
            json!({"count":null, "complete":false, "truncated":false})
        );
        assert_eq!(result["complete"], false);
    }

    #[test]
    fn at_most_one_bounded_request() {
        let numbers = (1..=25).collect::<Vec<_>>();
        let api = fake(numbers.iter().map(|&n| issue(n, vec![], vec![])).collect());
        assert_eq!(read(&api, &repo(), &[]).unwrap()["counts"], json!({}));
        assert!(read(&api, &repo(), &[1; 26]).is_err());
        assert!(api.queries.borrow().is_empty());
        assert_eq!(read(&api, &repo(), &numbers).unwrap()["complete"], true);
        let queries = api.queries.borrow();
        assert_eq!(queries.len(), 1);
        let query = &queries[0];
        assert!(query.contains("i24: issue(number: 25)"));
        assert!(query.contains("closedByPullRequestsReferences(first: 10, includeClosedPrs: true)"));
        assert!(query.contains("timelineItems(itemTypes: [CROSS_REFERENCED_EVENT], last: 10)"));
    }
}
