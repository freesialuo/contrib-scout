//! One bounded supplementary read per historical pull request.
use super::{is_bot_author, is_maintainer, not_found, partial, Api, Repo, COMMENT_AUTHOR};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

pub(crate) fn read(api: &dyn Api, repo: &Repo, number: u64) -> Result<Value> {
    let query = format!(
        "query PullRequestHistory($owner: String!, $name: String!, $number: Int!) {{
          repository(owner: $owner, name: $name) {{
            pullRequest(number: $number) {{
              state
              reviews(last: 50, states: [APPROVED, CHANGES_REQUESTED, COMMENTED, DISMISSED]) {{
                pageInfo {{ hasPreviousPage }}
                nodes {{ author {{ login __typename }} authorAssociation createdAt: submittedAt body url state }}
              }}
              comments(last: 100) {{
                pageInfo {{ hasPreviousPage }}
                nodes {{ {COMMENT_AUTHOR} body url }}
              }}
              reviewThreads(last: 20) {{
                pageInfo {{ hasPreviousPage }}
                nodes {{ comments(last: 10) {{
                  pageInfo {{ hasPreviousPage }}
                  nodes {{ {COMMENT_AUTHOR} body url state }}
                }} }}
              }}
              timelineItems(itemTypes: [CLOSED_EVENT, REOPENED_EVENT], last: 10) {{
                pageInfo {{ hasPreviousPage }}
                nodes {{
                  __typename
                  ... on ClosedEvent {{ actor {{ login __typename }} createdAt url }}
                  ... on ReopenedEvent {{ createdAt }}
                }}
              }}
            }}
          }}
        }}"
    );
    let vars = json!({"owner":repo.owner, "name":repo.name, "number":number});
    let (data, errors) = api.graphql(&query, &vars)?;
    not_found(&data, &errors, repo)?;
    partial(&errors, &format!("{repo}#{number}"))?;
    let pr = &data["repository"]["pullRequest"];
    let state = pr["state"].as_str().context("missing pull request state")?;
    ensure!(
        matches!(state, "CLOSED" | "OPEN" | "MERGED"),
        "unknown pull request state"
    );
    let mut entries = Vec::new();
    let mut truncated = false;
    let events = nodes(&pr["timelineItems"], &mut truncated)?;
    let mut interval_known = !truncated;
    let mut closed = false;
    let mut reopened_at = None;
    for event in events {
        match event["__typename"].as_str() {
            Some("ClosedEvent") => {
                interval_known &= !closed;
                closed = true;
                entries.push(entry(event, "closed")?);
            }
            Some("ReopenedEvent") => {
                interval_known &= closed;
                closed = false;
                reopened_at = Some(timestamp(event)?);
            }
            _ => anyhow::bail!("invalid PR history event"),
        }
    }
    if state == "CLOSED" {
        interval_known &= closed;
    }
    for (field, kind) in [("reviews", "review"), ("comments", "comment")] {
        for node in nodes(&pr[field], &mut truncated)? {
            entries.push(entry(node, kind)?);
        }
    }
    for thread in nodes(&pr["reviewThreads"], &mut truncated)? {
        for node in nodes(&thread["comments"], &mut truncated)? {
            // A viewer's unpublished draft isn't evidence to share with other readers.
            match node["state"].as_str() {
                Some("PENDING") => continue,
                Some("SUBMITTED") => entries.push(entry(node, "inline")?),
                _ => anyhow::bail!("invalid inline review state"),
            }
        }
    }
    entries.sort_by(|a, b| a["created_at"].as_str().cmp(&b["created_at"].as_str()));
    Ok(json!({
        "state":state, "partial":!interval_known, "complete":!truncated && interval_known, "truncated":truncated,
        "closure":closure(&entries, state == "CLOSED" && interval_known, reopened_at), "entries":entries
    }))
}

fn nodes<'a>(connection: &'a Value, truncated: &mut bool) -> Result<&'a [Value]> {
    *truncated |= connection["pageInfo"]["hasPreviousPage"]
        .as_bool()
        .context("missing PR history page info")?;
    Ok(connection["nodes"]
        .as_array()
        .context("missing PR history nodes")?)
}

fn timestamp(node: &Value) -> Result<&str> {
    let time = node["createdAt"]
        .as_str()
        .context("missing PR history time")?;
    chrono::DateTime::parse_from_rfc3339(time).context("invalid PR history time")?;
    Ok(time)
}

fn entry(node: &Value, kind: &str) -> Result<Value> {
    let closed = kind == "closed";
    let actor = node
        .get(if closed { "actor" } else { "author" })
        .context("missing PR history author")?;
    let nonempty = |field: &Value| field.as_str().is_some_and(|s| !s.trim().is_empty());
    ensure!(
        actor.is_null() || (nonempty(&actor["login"]) && nonempty(&actor["__typename"])),
        "invalid PR history author"
    );
    let bot = is_bot_author(actor);
    let body = if closed {
        ""
    } else {
        ensure!(
            nonempty(&node["authorAssociation"]),
            "missing PR history association"
        );
        node["body"].as_str().context("missing PR history body")?
    };
    let created_at = timestamp(node)?;
    let url = node["url"].as_str().context("missing PR history URL")?;
    ensure!(url.starts_with("https://"), "invalid PR history URL");
    let mut out = json!({
        "kind":kind, "author":actor["login"], "association":node["authorAssociation"],
        "bot":bot, "maintainer":!closed && !actor.is_null() && !bot && is_maintainer(node),
        "created_at":created_at, "url":url, "body":body
    });
    if kind == "review" {
        ensure!(
            matches!(
                node["state"].as_str(),
                Some("APPROVED" | "CHANGES_REQUESTED" | "COMMENTED" | "DISMISSED")
            ),
            "invalid review state"
        );
        out["state"] = node["state"].clone();
    }
    Ok(out)
}

// A review state, a nearby objection or a quote is not a reason for closing.
// Recognize only direct explanations by the actor of the final close. Preserve
// the full discussion for readers, including reasons in other languages.
fn closure(entries: &[Value], known_close: bool, reopened_at: Option<&str>) -> Value {
    let last = entries.iter().rev().find(|e| e["kind"] == "closed");
    let mut evidence = Vec::new();
    let mut status = "unknown";
    for e in entries {
        let body = e["body"].as_str().unwrap_or_default().trim();
        if body.is_empty() || e["bot"] == true || e["author"].is_null() {
            continue;
        }
        status = "discussion_only";
        if known_close
            && last.is_some_and(|c| c["bot"] == false && c["author"] == e["author"])
            && e["created_at"].as_str() > reopened_at
            && explicit_reason(body)
        {
            evidence.push(&e["url"]);
        }
    }
    if !evidence.is_empty() {
        status = "stated";
    }
    json!({"status":status, "last_reopened_at":reopened_at, "evidence_urls":evidence})
}

fn explicit_reason(body: &str) -> bool {
    let first = body.lines().next().unwrap_or_default().to_ascii_lowercase();
    !first.contains(['?', '？'])
        && [
            "closing because ",
            "closing this because ",
            "closing this pr because ",
            "closing as ",
            "closing this as ",
            "closing this pr as ",
            "closed because ",
            "closed this pr because ",
            "reason for closing:",
            "关闭原因：",
            "关闭原因:",
            "关闭此 pr 的原因是",
            "关闭这个 pr 是因为",
        ]
        .iter()
        .any(|prefix| {
            first.strip_prefix(prefix).is_some_and(|s| {
                let reason = s.trim().trim_end_matches(['。', '.']);
                !matches!(reason, "" | "unknown" | "n/a" | "未知" | "不明")
                    && !reason.starts_with("soon as ")
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::GraphqlError;
    use std::cell::Cell;

    struct Fake {
        pr: Value,
        called: Cell<bool>,
        errors: Vec<GraphqlError>,
    }

    impl Api for Fake {
        fn rest_get(&self, _: &str, _: &[(&str, String)]) -> Result<Value> {
            panic!("history should only use GraphQL");
        }

        fn graphql(&self, query: &str, vars: &Value) -> Result<(Value, Vec<GraphqlError>)> {
            assert!(!self.called.replace(true));
            for field in [
                "reviews(",
                "reviewThreads(",
                "comments(",
                "CLOSED_EVENT",
                "REOPENED_EVENT",
            ] {
                assert!(query.contains(field));
            }
            assert!(query.contains("createdAt: submittedAt"));
            assert_eq!(vars["number"], 7334);
            Ok((
                json!({"repository":{"pullRequest":self.pr}}),
                self.errors.clone(),
            ))
        }
    }

    fn connection(nodes: Value) -> Value {
        json!({"nodes":nodes, "pageInfo":{"hasPreviousPage":false}})
    }

    fn fixture() -> Fake {
        Fake {
            pr: json!({
                "state":"CLOSED",
                "comments":connection(json!([])), "reviews":connection(json!([])),
                "reviewThreads":connection(json!([])),
                "timelineItems":connection(json!([{
                    "__typename":"ClosedEvent", "actor":{"login":"closer", "__typename":"User"},
                    "createdAt":"2026-05-04T12:01:00Z",
                    "url":"https://github.com/MaaEnd/MaaEnd/pull/7334#event-1"
                }]))
            }),
            called: Cell::new(false),
            errors: vec![],
        }
    }

    fn comment(body: &str) -> Value {
        json!({
            "author":{"login":"closer","__typename":"User"}, "authorAssociation":"MEMBER",
            "body":body, "createdAt":"2026-05-04T12:00:00Z",
            "url":"https://github.com/MaaEnd/MaaEnd/pull/7334#issuecomment-6898753613"
        })
    }

    fn run(api: &Fake) -> Result<Value> {
        read(api, &"MaaEnd/MaaEnd".parse().unwrap(), 7334)
    }

    #[test]
    fn maaend_7334_missing_device_verification_is_discussion() {
        let mut api = fixture();
        // Excerpt from the PR discussion. Reviews and actors here are synthetic.
        let mut feedback =
            comment("> 实机验证还没做。\n\n我觉得提交pr起码要保证自己环境下测试一遍");
        feedback["author"]["login"] = json!("ModiAWA");
        feedback["authorAssociation"] = json!("CONTRIBUTOR");
        let mut review = comment("");
        review["state"] = json!("CHANGES_REQUESTED");
        review["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/7334#pullrequestreview-2");
        let mut inline = comment("Which environment?");
        inline["state"] = json!("SUBMITTED");
        inline["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/7334#discussion_r3");
        api.pr["reviews"]["nodes"] = json!([review]);
        api.pr["comments"]["nodes"] = json!([feedback]);
        api.pr["reviewThreads"]["nodes"] = json!([{"comments":connection(json!([inline]))}]);
        let result = run(&api).unwrap();
        assert_eq!(result["closure"]["status"], "discussion_only");
        assert_eq!(result["state"], "CLOSED");
        assert_eq!(result["complete"], true);
        assert_eq!(result["truncated"], false);
        let entries = result["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        let entry = |kind: &str| entries.iter().find(|e| e["kind"] == kind).unwrap();
        assert_eq!(entry("comment")["author"], "ModiAWA");
        assert_eq!(entry("comment")["association"], "CONTRIBUTOR");
        assert_eq!(entry("comment")["maintainer"], false);
        assert_eq!(entry("comment")["body"], feedback["body"]);
        assert_eq!(entry("comment")["url"], feedback["url"]);
        assert_eq!(entry("review")["maintainer"], true);
        assert_eq!(entry("review")["state"], "CHANGES_REQUESTED");
        assert_eq!(entry("inline")["url"], inline["url"]);
        assert_eq!(entry("closed")["created_at"], "2026-05-04T12:01:00Z");
        assert_eq!(entry("closed")["author"], "closer");
        assert!(entry("closed")["association"].is_null());
        assert_eq!(
            entry("closed")["url"],
            api.pr["timelineItems"]["nodes"][0]["url"]
        );
    }

    #[test]
    fn only_explicit_explanations_from_the_closer_are_cited() {
        for body in [
            "Closing this PR because it duplicates #42.",
            "关闭原因：已由 #42 解决",
        ] {
            let mut api = fixture();
            let explanation = comment(body);
            api.pr["comments"]["nodes"] = json!([explanation]);
            let result = run(&api).unwrap();
            assert_eq!(result["closure"]["status"], "stated");
            assert_eq!(
                result["closure"]["evidence_urls"],
                json!([explanation["url"]])
            );
        }
        for body in [
            "> Closing because outdated",
            "Not closing because of this.",
            "Closing because ",
            "Closing as soon as the tests pass",
            "关闭原因：未知",
        ] {
            let mut api = fixture();
            api.pr["comments"]["nodes"] = json!([comment(body)]);
            assert_eq!(run(&api).unwrap()["closure"]["status"], "discussion_only");
        }
        let mut api = fixture();
        api.pr["comments"]["nodes"] = json!([comment("Closing because of #42")]);
        api.pr["timelineItems"]["nodes"][0]["actor"]["login"] = json!("someone-else");
        assert_eq!(run(&api).unwrap()["closure"]["status"], "discussion_only");
    }

    #[test]
    fn no_human_evidence_means_unknown_even_if_a_member_bot_comments() {
        assert_eq!(run(&fixture()).unwrap()["closure"]["status"], "unknown");
        let mut api = fixture();
        let mut bot = comment("Closing because this is stale");
        bot["author"]["__typename"] = json!("Bot");
        let mut deleted = comment("Closing because this is stale");
        deleted["author"] = Value::Null;
        api.pr["comments"]["nodes"] = json!([bot, deleted]);
        let result = run(&api).unwrap();
        assert_eq!(result["closure"]["status"], "unknown");
        assert_eq!(result["entries"][0]["bot"], true);
        assert_eq!(result["entries"][0]["maintainer"], false);
        assert_eq!(result["entries"][1]["maintainer"], false);
    }

    #[test]
    fn reopens_and_second_closes_do_not_inherit_previous_explanations() {
        let mut api = fixture();
        api.pr["comments"]["nodes"] = json!([comment("Closing as duplicate of #42")]);
        api.pr["state"] = json!("OPEN");
        let result = run(&api).unwrap();
        assert_eq!(result["state"], "OPEN");
        assert_eq!(result["closure"]["status"], "discussion_only");
        let mut api = fixture();
        api.pr["comments"]["nodes"] = json!([comment("Closing as duplicate of #42")]);
        let mut second = api.pr["timelineItems"]["nodes"][0].clone();
        second["createdAt"] = json!("2026-05-05T00:00:00Z");
        api.pr["timelineItems"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(second);
        assert_eq!(run(&api).unwrap()["closure"]["status"], "discussion_only");
    }

    #[test]
    fn only_explanations_after_the_last_reopen_belong_to_the_final_close() {
        for (time, expected) in [
            ("10:01", "discussion_only"),
            ("11:00", "discussion_only"), // Order within the same second is unknown.
            ("11:59", "stated"),
            ("12:01", "stated"),
        ] {
            let mut api = fixture();
            let mut explanation = comment("Closing as duplicate of #42");
            explanation["createdAt"] = json!(format!("2026-05-04T{time}:00Z"));
            api.pr["comments"]["nodes"] = json!([explanation]);
            let mut first = api.pr["timelineItems"]["nodes"][0].clone();
            first["createdAt"] = json!("2026-05-04T10:00:00Z");
            let mut last = first.clone();
            last["createdAt"] = json!("2026-05-04T12:00:00Z");
            api.pr["timelineItems"]["nodes"] = json!([
                first, {"__typename":"ReopenedEvent", "createdAt":"2026-05-04T11:00:00Z"}, last
            ]);
            let result = run(&api).unwrap();
            assert_eq!(result["closure"]["status"], expected);
            assert_eq!(
                result["closure"]["last_reopened_at"],
                "2026-05-04T11:00:00Z"
            );
            assert_eq!(result["complete"], true);
            assert_eq!(result["entries"].as_array().unwrap().len(), 3);
            if expected == "discussion_only" {
                assert_eq!(result["closure"]["evidence_urls"], json!([]));
            }
        }
    }

    #[test]
    fn missing_or_truncated_reopen_boundaries_cannot_establish_a_reason() {
        for truncated in [false, true] {
            let mut api = fixture();
            api.pr["comments"]["nodes"] = json!([comment("Closing because of #42")]);
            if truncated {
                api.pr["timelineItems"]["pageInfo"]["hasPreviousPage"] = json!(true);
            } else {
                let mut first = api.pr["timelineItems"]["nodes"][0].clone();
                first["createdAt"] = json!("2026-05-04T10:00:00Z");
                api.pr["timelineItems"]["nodes"]
                    .as_array_mut()
                    .unwrap()
                    .insert(0, first);
            }
            let result = run(&api).unwrap();
            assert_eq!(result["closure"]["status"], "discussion_only");
            assert_eq!(result["complete"], false);
            assert_eq!(result["truncated"], truncated);
            assert_eq!(result["partial"], true);
        }
    }

    #[test]
    fn missing_close_event_keeps_discussion_but_is_incomplete() {
        let mut api = fixture();
        api.pr["timelineItems"]["nodes"] = json!([]);
        api.pr["comments"]["nodes"] = json!([comment("Closing because of #42")]);
        let result = run(&api).unwrap();
        assert_eq!(result["entries"][0]["body"], "Closing because of #42");
        assert_eq!(result["closure"]["status"], "discussion_only");
        assert_eq!(result["truncated"], false);
        assert_eq!(result["complete"], false);
    }

    #[test]
    fn unpublished_inline_notes_are_private_and_missing_states_are_invalid() {
        let mut api = fixture();
        let mut draft = comment("Closing because of #42");
        draft["state"] = json!("PENDING");
        api.pr["reviewThreads"]["nodes"] = json!([{"comments":connection(json!([draft]))}]);
        let result = run(&api).unwrap();
        assert_eq!(result["entries"].as_array().unwrap().len(), 1);
        assert_eq!(result["closure"]["status"], "unknown");
        let mut api = fixture();
        api.pr["reviewThreads"]["nodes"] =
            json!([{"comments":connection(json!([comment("draft?")]))}]);
        assert!(run(&api).is_err());
    }

    #[test]
    fn earlier_pages_and_malformed_answers_never_count_as_complete() {
        for field in [
            "reviews",
            "comments",
            "timelineItems",
            "reviewThreads",
            "inline",
        ] {
            let mut api = fixture();
            api.pr["reviewThreads"]["nodes"] = json!([{"comments":connection(json!([]))}]);
            let page = if field == "inline" {
                &mut api.pr["reviewThreads"]["nodes"][0]["comments"]
            } else {
                &mut api.pr[field]
            };
            page["pageInfo"]["hasPreviousPage"] = json!(true);
            let result = run(&api).unwrap();
            assert_eq!(result["truncated"], true);
            assert_eq!(result["partial"], field == "timelineItems");
            assert_eq!(result["complete"], false);
        }
        for field in ["url", "createdAt", "authorAssociation"] {
            let mut api = fixture();
            let mut node = comment("test");
            node[field] = json!("");
            api.pr["comments"]["nodes"] = json!([node]);
            assert!(run(&api).is_err());
        }
        for broken in [
            Value::Null,
            json!({"nodes":[]}),
            connection(json!([null])),
            connection(json!([{}])),
        ] {
            let mut api = fixture();
            api.pr["reviews"] = broken;
            assert!(run(&api).is_err());
        }
        let mut api = fixture();
        api.errors.push(GraphqlError {
            field: None,
            kind: None,
            message: "timeout".to_owned(),
        });
        assert!(run(&api).is_err());
    }
}
