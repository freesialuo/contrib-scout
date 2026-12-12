//! Preserve each maintainer's words and context. No vote, latest-wins rule
//! or inference from a PR being closed or merged.

use super::MAINTAINER_ASSOCIATIONS;
use serde_json::{json, Value};

/// Recognize a direct opening statement, allowing a rationale after it.
/// Keep questions, qualifications and possible reversals as discussion.
/// A PR may reference several issues, so "this request" on a PR cannot
/// safely be assigned to the issue we are reading.
fn position(body: &str, on_pr: bool) -> (&'static str, &'static str) {
    let text = body.trim().to_ascii_lowercase();
    let (first, rest) = text
        .split_once(['.', '!', '。', '！', '\n'])
        .unwrap_or((&text, ""));
    let qualifications = "如果 除非 前提 只要 的话 仅限 仅在 原话 转述 引用 说的 改主意 撤回 收回";
    let reversals = "但我 支持 反对 赞成 推荐 同意";
    let caveats =
        "if unless provided but however not retract said quote support oppose changed anymore";
    if text.contains(['?', '？', '>', '“', '"', '`'])
        || qualifications
            .split_whitespace()
            .any(|cue| text.contains(cue))
        || reversals.split_whitespace().any(|cue| rest.contains(cue))
        || rest
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| caveats.split_whitespace().any(|cue| cue == word))
    {
        return ("unknown", "discussion");
    }
    let statement = first.trim_end();
    let change = statement
        .strip_prefix("我其实")
        .or_else(|| statement.strip_prefix('我'))
        .unwrap_or(statement);
    if ["不推荐改成", "不是很推荐改成", "不建议改成"]
        .iter()
        .any(|prefix| {
            change.strip_prefix(prefix).is_some_and(|target| {
                // The variable part must be one proposed change, not another
                // clause attributing or qualifying the apparent objection.
                !target.trim().is_empty()
                    && !target.contains([',', '，', ';', '；', ':', '：', '但'])
                    && !reversals.split_whitespace().any(|cue| target.contains(cue))
            })
        })
    {
        return ("implementation", "opposition");
    }
    match statement {
        "i support this request" | "i support this feature" | "我支持这个需求" | "支持这个需求"
            if !on_pr =>
        {
            ("request", "support")
        }
        "i oppose this request" | "i oppose this feature" | "我反对这个需求" | "反对这个需求"
            if !on_pr =>
        {
            ("request", "opposition")
        }
        "i support this approach"
        | "i support this implementation"
        | "我支持这个方案"
        | "支持这个方案" => ("implementation", "support"),
        "i oppose this approach"
        | "i oppose this implementation"
        | "我反对这个方案"
        | "反对这个方案" => ("implementation", "opposition"),
        _ => ("unknown", "discussion"),
    }
}

fn record(entries: &mut Vec<Value>, source: &Value, pr: Option<&Value>) -> bool {
    if source["source_incomplete"] == true {
        return false;
    }
    if source["bot"] == true
        || !source["association"]
            .as_str()
            .is_some_and(|a| MAINTAINER_ASSOCIATIONS.contains(&a))
    {
        return true;
    }
    let kind = if pr.is_some() {
        source["kind"].as_str().unwrap_or_default()
    } else {
        "issue_comment"
    };
    if kind == "closed" {
        return true;
    }
    if source["bot"] != false
        || ["author", "url", "created_at"]
            .iter()
            .any(|&k| source[k].as_str().is_none_or(str::is_empty))
    {
        return false;
    }
    let body = source["body"].as_str().unwrap_or_default();
    let (scope, stance) = match (kind, source["state"].as_str(), position(body, pr.is_some())) {
        ("review", Some("APPROVED"), _) => ("implementation", "support"),
        ("review", Some("CHANGES_REQUESTED"), ("unknown", _)) => ("implementation", "discussion"),
        _ if body.trim().is_empty() => return true,
        (_, _, explicit) => explicit,
    };
    let mut entry = json!({
        "kind":kind, "author":source["author"], "association":source["association"],
        "created_at":source["created_at"], "url":source["url"], "quote":body,
        "scope":scope, "stance":stance
    });
    if let Some(pr) = pr {
        entry["pr_url"] = pr["url"].clone();
        if kind == "review" {
            entry["state"] = source["state"].clone();
        }
    }
    entries.push(entry);
    true
}

pub(crate) fn collect(issue: &Value) -> Value {
    let mut entries = Vec::new();
    let mut complete = issue["comment_evidence_incomplete"] != true
        && issue["comments"].is_array()
        && issue["comments_omitted"] == 0
        && issue["pr_references_truncated"] == false;
    for comment in issue["comments"].as_array().into_iter().flatten() {
        complete &= comment["url"].is_string() && record(&mut entries, comment, None);
    }
    let repo = issue["moved_to"].as_str().or_else(|| {
        let url = issue["url"].as_str()?.strip_prefix("https://github.com/")?;
        Some(url.split_once("/issues/")?.0)
    });
    for key in ["closed_unmerged_prs", "merged_prs"] {
        let Some(prs) = issue[key].as_array() else {
            complete = false;
            continue;
        };
        for pr in prs {
            let (Some(local), Some(other)) = (repo, pr["repo"].as_str()) else {
                complete = false;
                continue;
            };
            if !local.eq_ignore_ascii_case(other) {
                continue;
            }
            let history = &pr["history"];
            complete &= history["complete"] == true
                && history["truncated"] == false
                && history["entries"].is_array();
            for source in history["entries"].as_array().into_iter().flatten() {
                complete &= record(&mut entries, source, Some(pr));
            }
        }
    }
    json!({"complete":complete, "entries":entries})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(author: &str, body: &str) -> Value {
        json!({
            "author":author, "association":"MEMBER", "bot":false,
            "created_at":"2026-11-10T13:17:05Z",
            "url":"https://github.com/MaaEnd/MaaEnd/issues/7138#issuecomment-1", "body":body
        })
    }

    fn issue(comments: Vec<Value>) -> Value {
        json!({
            "url":"https://github.com/MaaEnd/MaaEnd/issues/7138",
            "comments":comments, "comments_omitted":0, "pr_references_truncated":false,
            "closed_unmerged_prs":[], "merged_prs":[]
        })
    }

    fn pr(number: u64, entries: Vec<Value>) -> Value {
        json!({
            "repo":"maaend/maaend", "number":number, "evidence":"body",
            "url":format!("https://github.com/MaaEnd/MaaEnd/pull/{number}"),
            "history":{"entries":entries, "complete":true, "truncated":false}
        })
    }

    #[test]
    fn disagreements_and_reversals_keep_the_original_evidence() {
        let mut later = comment("alice", "我反对这个需求。");
        later["created_at"] = json!("2026-11-15T12:30:00Z");
        later["url"] = json!("https://github.com/MaaEnd/MaaEnd/issues/7138#issuecomment-3");
        let out = collect(&issue(vec![
            comment("alice", "I support this feature."),
            comment("bob", "I oppose this request!"),
            later.clone(),
            comment("bob", "我支持这个方案。"),
        ]));
        assert_eq!(out["complete"], true);
        let entries = out["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["stance"], "support");
        assert_eq!(entries[1]["stance"], "opposition");
        assert_eq!(entries[2]["stance"], "opposition");
        assert_eq!(entries[2]["scope"], "request");
        for key in ["author", "association", "created_at", "url"] {
            assert_eq!(entries[2][key], later[key]);
        }
        assert_eq!(entries[2]["quote"], later["body"]);
        assert_eq!(entries[3]["scope"], "implementation");
        assert_eq!(entries[3]["stance"], "support");
    }

    #[test]
    fn explicit_feedback_survives_review_state_and_incomplete_history() {
        let mut review = comment("sam", "I oppose this approach.");
        review["kind"] = json!("review");
        review["state"] = json!("CHANGES_REQUESTED");
        review["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/7334#pullrequestreview-3");
        let mut closed = review.clone();
        closed["kind"] = json!("closed");
        let mut item = issue(vec![]);
        item["closed_unmerged_prs"] = json!([pr(7334, vec![review, closed])]);
        item["closed_unmerged_prs"][0]["history"]["complete"] = json!(false);
        let out = collect(&item);
        assert_eq!(out["complete"], false);
        assert_eq!(out["entries"].as_array().unwrap().len(), 1);
        assert_eq!(out["entries"][0]["stance"], "opposition");
        assert_eq!(out["entries"][0]["scope"], "implementation");
    }

    #[test]
    fn advice_to_switch_tasks_needs_a_specific_objection() {
        let mut advice = comment("alice", "我不推荐改成轮询。\n建议换一个任务。");
        advice["kind"] = json!("comment");
        advice["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/45#issuecomment-1");
        let mut suggestion = advice.clone();
        suggestion["body"] = json!("建议换一个任务。");
        let mut item = issue(vec![]);
        item["closed_unmerged_prs"] = json!([pr(45, vec![advice, suggestion])]);
        let out = collect(&item);
        assert_eq!(out["entries"][0]["stance"], "opposition");
        assert_eq!(out["entries"][1]["stance"], "discussion");
    }

    #[test]
    fn clear_opening_with_a_rationale_keeps_its_scope() {
        let out = collect(&issue(vec![
            comment("alice", "我不推荐改成定时轮询。这样会持续唤醒设备。"),
            comment("bob", "I support this request. It helps first-time users."),
            comment("bob", "我支持这个方案！\n它可以节省内存。"),
        ]));
        let entries = &out["entries"];
        assert_eq!(entries[0]["scope"], "implementation");
        assert_eq!(entries[0]["stance"], "opposition");
        assert_eq!(entries[1]["scope"], "request");
        assert_eq!(entries[1]["stance"], "support");
        assert_eq!(entries[2]["scope"], "implementation");
        assert_eq!(entries[2]["stance"], "support");
    }

    #[test]
    fn questions_quotes_conditions_and_negation_are_not_explicit_positions() {
        let texts = [
            "> I support this feature.",
            "I support this feature if it works.",
            "I don't oppose this approach.",
            "I support this feature?",
            "I support this feature.\nOnly if we can test it.",
            "如果能验证，我支持这个需求。",
            "我不反对这个方案。",
            "可以复现吗？",
            "I support this approach. But I changed my mind.",
            "我支持这个方案。\n但我现在反对了。",
            "我支持这个需求。前提是能测试。",
            "我不推荐改成轮询吗？",
            "我不推荐改成轮询。除非能验证。",
            "我不推荐改成轮询。后来我改主意了。",
            "“我支持这个需求。”是其他人的意见。",
            "I support this feature. That's what Alice said.",
            "I support this feature. I retract that.",
            "I support this feature. I changed my mind.",
            "I support this feature. I don't anymore.",
            "我不推荐改成轮询。这是他之前说的。",
            "我支持这个方案。仅限于测试环境。",
        ];
        let out = collect(&issue(texts.iter().map(|s| comment("alice", s)).collect()));
        let entries = out["entries"].as_array().unwrap();
        assert_eq!(entries.len(), texts.len());
        for entry in entries {
            assert_eq!(entry["stance"], "discussion");
            assert_eq!(entry["scope"], "unknown");
        }
    }

    #[test]
    fn maaend_discouragement_is_specific_to_the_pr_even_on_multiple_issues() {
        let mut advice = comment("overflow65537", "我其实不是很推荐改成同时召唤 3 人\n虽然有点想法，但是变量太多\n\n我一开始的想法是\n给 waitchat 节点改成 or\n里面是 3 个节点\n\n默认是不命中任何文字\n\n然后选择阶段使用 3 个节点分别选择第一个，第二个，第三个有礼物的干员\n每个节点分别 override 对应的 waitchat 子节点\n\n不过我还是这句话\n这有点太过复杂了\n你还是换一个 good first issue 吧（");
        advice["kind"] = json!("comment");
        advice["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/7186#issuecomment-6768337568");
        for number in [3846, 6572] {
            let mut item = issue(vec![]);
            item["url"] = json!(format!("https://github.com/MaaEnd/MaaEnd/issues/{number}"));
            item["closed_unmerged_prs"] = json!([pr(7186, vec![advice.clone()])]);
            let out = collect(&item);
            let entry = &out["entries"][0];
            assert_eq!(entry["quote"], advice["body"]);
            assert_eq!(entry["url"], advice["url"]);
            assert_eq!(entry["pr_url"], item["closed_unmerged_prs"][0]["url"]);
            assert_eq!(entry["scope"], "implementation");
            assert_eq!(entry["stance"], "opposition");
        }
    }

    #[test]
    fn pr_reviews_and_missing_device_verification_never_decide_the_request() {
        // Synthetic review for the insufficient device verification scenario.
        let mut review = comment("alice", "请补充实机验证");
        review["kind"] = json!("review");
        review["state"] = json!("CHANGES_REQUESTED");
        review["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/7334#pullrequestreview-1");
        let mut approval = review.clone();
        approval["state"] = json!("APPROVED");
        approval["body"] = json!("");
        approval["url"] = json!("https://github.com/MaaEnd/MaaEnd/pull/8000#pullrequestreview-2");
        let mut ambiguous = review.clone();
        ambiguous["kind"] = json!("inline");
        ambiguous["body"] = json!("I oppose this request.");
        let mut item = issue(vec![]);
        item["closed_unmerged_prs"] = json!([pr(7334, vec![review, ambiguous])]);
        item["merged_prs"] = json!([pr(8000, vec![approval])]);
        let out = collect(&item);
        let entries = out["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["state"], "CHANGES_REQUESTED");
        assert_eq!(entries[0]["scope"], "implementation");
        assert_eq!(entries[0]["stance"], "discussion");
        assert_eq!(entries[1]["stance"], "discussion");
        assert_eq!(entries[1]["scope"], "unknown");
        assert_eq!(entries[2]["stance"], "support");
        assert_eq!(entries[2]["scope"], "implementation");
    }

    #[test]
    fn excludes_bots_nonmembers_foreign_maintainers_and_weak_references() {
        let mut bot = comment("ci", "I oppose this request.");
        bot["bot"] = json!(true);
        let mut guest = comment("outsider", "I support this feature.");
        guest["association"] = json!("CONTRIBUTOR");
        let mut item = issue(vec![bot, guest]);
        let mut human = comment("maintainer", "I oppose this approach.");
        human["kind"] = json!("comment");
        let mut foreign = pr(1, vec![human.clone()]);
        foreign["repo"] = json!("outside/maaend");
        foreign["url"] = json!("https://github.com/outside/maaend/pull/1");
        item["closed_unmerged_prs"] = json!([foreign]);
        item["cross_referenced_prs"] = json!([pr(7795, vec![human])]);
        assert_eq!(collect(&item), json!({"complete":true,"entries":[]}));
        item["moved_to"] = json!("maaend/maaend");
        item["comments"][1]["association"] = json!("OWNER");
        let out = collect(&item);
        assert_eq!(out["entries"].as_array().unwrap().len(), 1);
        assert_eq!(out["entries"][0]["association"], "OWNER");
    }

    #[test]
    fn a_change_target_cannot_include_a_qualification_or_another_position() {
        for text in [
            "我不推荐改成轮询，是小王的原话，我本人支持改成轮询。",
            "我不推荐改成轮询是小王的原话。",
            "我不推荐改成轮询但现在支持。",
            "我不推荐改成轮询，除非有实机测试。",
            "我不推荐改成轮询仅在低功耗设备上成立。",
        ] {
            let out = collect(&issue(vec![comment("alice", text)]));
            assert_eq!(out["entries"][0]["stance"], "discussion", "{text}");
        }
        let out = collect(&issue(vec![comment("alice", "我不推荐改成轮询。")]));
        assert_eq!(out["entries"][0]["stance"], "opposition");
    }

    #[test]
    fn missing_comment_evidence_preserves_only_verifiable_sources() {
        let mut item = issue(vec![comment("alice", "我支持这个需求。")]);
        item["comment_evidence_incomplete"] = json!(true);
        let out = collect(&item);
        assert_eq!(out["complete"], false);
        assert_eq!(out["entries"][0]["author"], "alice");
        item["comment_evidence_incomplete"] = json!(false);
        assert_eq!(collect(&item)["complete"], true);
        item["comments"][0]["source_incomplete"] = json!(true);
        let out = collect(&item);
        assert_eq!(out, json!({"complete":false, "entries":[]}));
    }

    #[test]
    fn omitted_comments_missing_urls_and_partial_history_reduce_coverage() {
        let mut item = issue(vec![comment("alice", "I support this feature.")]);
        item["comments_omitted"] = json!(1);
        assert_eq!(collect(&item)["complete"], false);
        item["comments_omitted"] = json!(0);
        item["pr_references_truncated"] = json!(true);
        assert_eq!(collect(&item)["complete"], false);
        item["pr_references_truncated"] = json!(false);
        item["closed_unmerged_prs"] = json!([pr(7334, vec![])]);
        item["closed_unmerged_prs"][0]["history"]["truncated"] = json!(true);
        assert_eq!(collect(&item)["complete"], false);
        item["closed_unmerged_prs"][0]["history"] = json!({"complete":true, "truncated":false});
        assert_eq!(collect(&item)["complete"], false);
        item["closed_unmerged_prs"][0]["history"] = Value::Null;
        assert_eq!(collect(&item)["complete"], false);
        item["closed_unmerged_prs"] = json!([]);
        item["comments"][0].as_object_mut().unwrap().remove("url");
        assert_eq!(collect(&item)["complete"], false);
    }
}
