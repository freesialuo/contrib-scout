//! Optional reads have their own locks and clocks. Enrich only the output
//! copy, never the issue/list snapshot that dates a mark.
use crate::{clip, github, meta, App, Repo, ISSUES_TTL, ISSUE_TTL};
use anyhow::Result;
use chrono::Utc;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_HISTORY: usize = 5;
const MAX_BATCHES: usize = 4;

fn error_message(error: &anyhow::Error) -> String {
    const MAX_CHARS: usize = 300;
    let message = format!("{error:#}");
    if message.chars().nth(MAX_CHARS).is_some() {
        clip(&message, MAX_CHARS - 1) // Include the ellipsis in the limit.
    } else {
        message
    }
}

impl App<'_> {
    fn evidence(
        &self,
        key: &str,
        ttl: Duration,
        read: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        let fetched = self.store.fetch_validated(
            key,
            ttl,
            self.refresh,
            |v| match v.get("partial") {
                Some(partial) => partial.as_bool() == Some(false),
                None => v["complete"] == true && v["truncated"] == false, // Legacy cache row.
            },
            read,
        )?;
        let info = meta(&fetched);
        let mut value = fetched.value;
        // A validated legacy hit is complete under the old, stricter rule.
        if value.get("partial").is_none() {
            value["partial"] = json!(false);
        }
        value["meta"] = info;
        Ok(value)
    }

    pub(super) fn maintainers(&self, repo: &Repo) -> Result<Value> {
        let mut out = self.evidence(&format!("maintainers:{repo}"), ISSUES_TTL, || {
            github::activity::read(self.api, repo, Utc::now())
        })?;
        out["repo_mark"] = json!(self.repo_mark(repo)?);
        Ok(out)
    }

    pub(super) fn add_history(&self, issue: &mut Value) {
        let mut remaining = MAX_HISTORY;
        for field in ["closed_unmerged_prs", "merged_prs"] {
            for pr in issue[field].as_array_mut().into_iter().flatten() {
                let unavailable = |reason: &str| {
                    json!({"complete":false,"unavailable":reason,
                    "truncated":reason=="limit", "entries":[], "closure":{"status":"unknown","evidence_urls":[]}})
                };
                let repo = pr["repo"]
                    .as_str()
                    .and_then(|name| name.parse::<Repo>().ok());
                let (Some(repo), Some(number)) = (repo, pr["number"].as_u64()) else {
                    pr["history"] = unavailable("missing_target");
                    continue;
                };
                if remaining == 0 {
                    pr["history"] = unavailable("limit");
                    continue;
                }
                remaining -= 1;
                let history =
                    self.evidence(&format!("pr-history:{repo}#{number}"), ISSUE_TTL, || {
                        github::history::read(self.api, &repo, number)
                    });
                pr["history"] = match history {
                    Ok(mut history) => {
                        if history["state"] != pr["state"] {
                            history["state_changed"] = json!(true);
                            history["complete"] = json!(false);
                        }
                        history
                    }
                    Err(error) => {
                        let mut history = unavailable("read_failed");
                        history["error"] = json!(error_message(&error));
                        history
                    }
                };
            }
        }
        issue["maintainer_opinions"] = github::opinions::collect(issue);
    }

    // Spend the bounded query budget on rows actually shown. Sorting only
    // the query IDs lets readers reuse a batch across changes in mark order.
    pub(super) fn add_counts(
        &self,
        repo: &Repo,
        unmarked: &mut [Value],
        changed: &mut [Value],
        marked: &mut [Value],
    ) -> Vec<String> {
        let mut errors = Vec::new();
        let mut rows: Vec<_> = unmarked.iter_mut().chain(changed).chain(marked).collect();
        for (index, batch) in rows.chunks_mut(github::counts::MAX_ISSUES).enumerate() {
            let mut numbers: Vec<_> = batch
                .iter()
                .filter_map(|row| row["number"].as_u64())
                .collect();
            numbers.sort_unstable();
            let limited = index >= MAX_BATCHES;
            let answer = if limited {
                None
            } else {
                self.evidence(&format!("pr-counts:{repo}:{numbers:?}"), ISSUES_TTL, || {
                    github::counts::read(self.api, repo, &numbers)
                })
                .inspect_err(|error| {
                    let message = error_message(error);
                    if !errors.contains(&message) {
                        errors.push(message);
                    }
                })
                .ok()
            };
            for row in batch {
                let key = row["number"].to_string();
                let count = answer.as_ref().map_or(&Value::Null, |v| &v["counts"][&key]);
                row["closed_unmerged_prs_count"] = count["count"].clone();
                row["closed_unmerged_prs_count_complete"] = json!(count["complete"] == true);
                row["closed_unmerged_prs_count_truncated"] =
                    json!(limited || count["truncated"] == true);
            }
        }
        errors
    }
}
