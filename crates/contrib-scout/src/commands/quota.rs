//! `quota`: shared quota snapshots and all-agent window usage (§9, §10).
//! Local only: reads the `quota`, `request_log` and `rate_pauses` tables,
//! zero requests. Each resource reports `blocked_until` / `blocked_status`
//! (null unless a server-requested pause shared by all agents is in force)
//! and `usable`, the headroom above the reserve as reservation sees it
//! ([`Store::usable`]); `agents` splits the window usage per agent.
//!
//! [`Store::usable`]: contrib_scout_core::store::Store::usable

use super::Context;
use crate::render::Report;
use anyhow::Result;
use chrono::TimeDelta;
use contrib_scout_core::coordinator::Resource;
use serde_json::json;

pub fn run(ctx: &mut Context<'_>) -> Result<Report> {
    let config = ctx.config()?;
    let store = ctx.open_store()?;
    let now = ctx.now;
    let minute_ago = now - TimeDelta::minutes(1);
    let hour_ago = now - TimeDelta::hours(1);
    let windows = config.windows();
    let reserves = config.reserves();
    let snapshots = store.quotas()?;
    let pauses = store.rate_pauses(now)?;

    let minute = store.requests_since(None, minute_ago)?;
    let hour = store.requests_since(None, hour_ago)?;
    let search_minute = store.requests_since(Some(Resource::Search), minute_ago)?;
    let agents = store.requests_by_agent(now)?;

    let mut resources = Vec::new();
    let mut human = vec![format!(
        "{:<8} {:>9} {:>7} {:>8} {:>7} {:>6} {:>6}  {}",
        "RESOURCE", "REMAINING", "LIMIT", "RESERVE", "USABLE", "1MIN", "1H", "RESETS"
    )];
    for resource in Resource::ALL {
        let snapshot = snapshots.iter().find(|s| s.resource == resource);
        let used_minute = store.requests_since(Some(resource), minute_ago)?;
        let used_hour = store.requests_since(Some(resource), hour_ago)?;
        let reserve = reserves.get(resource);
        let pause = pauses.iter().find(|p| p.resource == resource);
        let usable = store.usable(resource, reserve, now)?;
        resources.push(json!({
            "resource": resource,
            "snapshot": snapshot,
            "reserve": reserve,
            "usable": usable,
            "requests_last_minute": used_minute,
            "requests_last_hour": used_hour,
            "blocked_until": pause.map(|p| p.blocked_until),
            "blocked_status": pause.map(|p| p.status),
        }));
        let (remaining, limit, resets) = match snapshot {
            Some(s) => (
                s.remaining.to_string(),
                s.limit.to_string(),
                s.reset_at.to_rfc3339(),
            ),
            None => ("-".into(), "-".into(), "not observed yet".into()),
        };
        let usable = usable.map_or_else(|| "-".into(), |u| u.to_string());
        human.push(format!(
            "{:<8} {:>9} {:>7} {:>8} {:>7} {:>6} {:>6}  {}",
            resource.as_str(),
            remaining,
            limit,
            reserve,
            usable,
            used_minute,
            used_hour,
            resets
        ));
    }
    human.push(String::new());
    human.push(format!(
        "All-agent windows: {minute}/{} per minute, {hour}/{} per hour, search {search_minute}/{} per minute",
        windows.per_minute, windows.per_hour, windows.search_per_minute
    ));
    human.push(String::new());
    if agents.is_empty() {
        human.push("No requests in the last hour.".into());
    } else {
        let label = |agent: &Option<String>| agent.as_deref().unwrap_or("(anonymous)").to_owned();
        let width = agents
            .iter()
            .map(|a| label(&a.agent).chars().count())
            .max()
            .unwrap_or(0)
            .max("AGENT".len());
        human.push(format!("{:<width$} {:>6} {:>6}", "AGENT", "1MIN", "1H"));
        for usage in &agents {
            human.push(format!(
                "{:<width$} {:>6} {:>6}",
                label(&usage.agent),
                usage.last_minute,
                usage.last_hour
            ));
        }
    }
    for pause in &pauses {
        let left = (pause.blocked_until - now).num_seconds().max(0);
        human.push(format!(
            "Paused by GitHub: {} until {} ({left}s left, HTTP {}); no agent sends {} requests until then",
            pause.resource,
            pause.blocked_until.to_rfc3339(),
            pause.status,
            pause.resource
        ));
    }

    let data = json!({
        "resources": resources,
        "agents": agents,
        "windows": {
            "per_minute": { "used": minute, "limit": windows.per_minute },
            "per_hour": { "used": hour, "limit": windows.per_hour },
            "search_per_minute": { "used": search_minute, "limit": windows.search_per_minute },
        },
    });
    let mut report = Report::new(data).human(human);
    report.meta.quota = snapshots;
    Ok(report)
}
