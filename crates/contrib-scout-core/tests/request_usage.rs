//! Read-only views of `request_log` and `quota` for the `quota` command:
//! per-agent usage (`data.agents`) and the `usable` headroom.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::config::WindowLimits;
use contrib_scout_core::coordinator::{QuotaSnapshot, Resource};
use contrib_scout_core::models::AgentId;
use contrib_scout_core::store::quota::AgentUsage;
use contrib_scout_core::store::Store;
use contrib_scout_core::ScoutError;

fn usage(agent: Option<&str>, last_minute: u32, last_hour: u32) -> AgentUsage {
    AgentUsage {
        agent: agent.map(str::to_owned),
        last_minute,
        last_hour,
    }
}

#[test]
fn requests_are_grouped_per_agent_with_the_window_boundary() {
    let mut store = Store::open(":memory:").unwrap();
    // Half a second past a whole second: the window start rounds down, as
    // in `requests_since` and `reserve_requests`.
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 500_000_000).unwrap();
    let ago = |seconds: i64| now - TimeDelta::seconds(seconds);
    let id = |name: &str| name.parse::<AgentId>().unwrap();
    let mut log = |agent: Option<&str>, at: DateTime<Utc>, resource: Resource| {
        store
            .log_request(resource, agent.map(id).as_ref(), Some(200), at)
            .unwrap();
    };

    // a1: every resource counts; a row exactly a minute old is still in the
    // minute window (`at >= now - window`, whole seconds), one older is not.
    log(Some("a1"), now, Resource::Core);
    log(Some("a1"), now, Resource::Search);
    log(Some("a1"), ago(59), Resource::Graphql);
    log(Some("a1"), ago(60), Resource::Core);
    log(Some("a1"), ago(61), Resource::Core);
    // a2: five older than a minute; ties a1 on last_hour, sorts after it.
    for _ in 0..5 {
        log(Some("a2"), ago(120), Resource::Core);
    }
    // Exactly an hour old: still in the hour window.
    log(Some("b0"), ago(3599), Resource::Core);
    log(Some("b0"), ago(3600), Resource::Core);
    // Ties on last_hour sort by agent, anonymous rows last.
    log(Some("z9"), ago(10), Resource::Core);
    log(Some("old"), ago(3600), Resource::Core);
    log(None, ago(3599), Resource::Core);
    // Older than an hour: outside every window.
    log(Some("gone"), ago(3601), Resource::Core);
    log(None, ago(7200), Resource::Core);

    let usage_now = store.requests_by_agent(now).unwrap();
    assert_eq!(
        usage_now,
        vec![
            usage(Some("a1"), 4, 5),
            usage(Some("a2"), 0, 5),
            usage(Some("b0"), 0, 2),
            usage(Some("old"), 0, 1),
            usage(Some("z9"), 1, 1),
            usage(None, 0, 1),
        ]
    );
    // The per-agent sums match the all-agent windows `quota` shows.
    let sum = |f: fn(&AgentUsage) -> u32| usage_now.iter().map(f).sum::<u32>();
    assert_eq!(
        sum(|u| u.last_minute),
        store
            .requests_since(None, now - TimeDelta::minutes(1))
            .unwrap()
    );
    assert_eq!(
        sum(|u| u.last_hour),
        store
            .requests_since(None, now - TimeDelta::hours(1))
            .unwrap()
    );
}

#[test]
fn pending_reservations_count_and_an_empty_log_lists_nobody() {
    let mut store = Store::open(":memory:").unwrap();
    let now = Utc::now();
    assert_eq!(store.requests_by_agent(now).unwrap(), vec![]);

    let agent: AgentId = "pending".parse().unwrap();
    store
        .log_request(Resource::Core, Some(&agent), None, now)
        .unwrap();
    assert_eq!(
        store.requests_by_agent(now).unwrap(),
        vec![usage(Some("pending"), 1, 1)]
    );
}

const RESERVE: u32 = 5;

fn snapshot(remaining: u32, reset_at: DateTime<Utc>, observed_at: DateTime<Utc>) -> QuotaSnapshot {
    QuotaSnapshot {
        resource: Resource::Core,
        limit: 5000,
        remaining,
        reset_at,
        observed_at,
    }
}

/// Whether a one-request reservation passes the quota-reserve check (the
/// windows are generous, so they never refuse).
fn reservation_granted(store: &mut Store, now: DateTime<Utc>) -> bool {
    let windows = WindowLimits {
        per_minute: 10_000,
        per_hour: 10_000,
        search_per_minute: 10_000,
    };
    match store.reserve_requests(Resource::Core, 1, None, RESERVE, windows, now) {
        Ok(_) => true,
        Err(error) => {
            assert_eq!(ScoutError::find(&error).unwrap().code(), "quota_reserved");
            false
        }
    }
}

#[test]
fn usable_mirrors_the_reservation_reserve_check() {
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
    let observed_at = now - TimeDelta::seconds(30);
    let later = now + TimeDelta::minutes(30);
    let earlier = now - TimeDelta::seconds(1);
    // (snapshot, pending rows since the snapshot, expected usable)
    let cases: [(Option<QuotaSnapshot>, u32, Option<u32>); 8] = [
        // Nothing observed: the reserve check does not apply.
        (None, 3, None),
        (Some(snapshot(8, later, observed_at)), 0, Some(3)),
        // In-flight requests are subtracted: 8 - 2 - 5.
        (Some(snapshot(8, later, observed_at)), 2, Some(1)),
        (Some(snapshot(8, later, observed_at)), 3, Some(0)),
        (Some(snapshot(5, later, observed_at)), 0, Some(0)),
        (Some(snapshot(0, later, observed_at)), 4, Some(0)),
        // A snapshot whose reset has passed (or is now) no longer limits.
        (Some(snapshot(0, earlier, observed_at)), 0, None),
        (Some(snapshot(0, now, observed_at)), 0, None),
    ];
    for (case, (snapshot, pending, expected)) in cases.into_iter().enumerate() {
        let mut store = Store::open(":memory:").unwrap();
        if let Some(snapshot) = &snapshot {
            store.record_quota(snapshot).unwrap();
        }
        for _ in 0..pending {
            store
                .log_request(Resource::Core, None, None, observed_at)
                .unwrap();
        }
        let usable = store.usable(Resource::Core, RESERVE, now).unwrap();
        assert_eq!(usable, expected, "case {case}");
        assert_eq!(
            usable.is_none_or(|u| u > 0),
            reservation_granted(&mut store, now),
            "case {case}: usable {usable:?}"
        );
    }
}

#[test]
fn usable_ignores_settled_older_and_other_resource_requests() {
    let mut store = Store::open(":memory:").unwrap();
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
    let observed_at = now - TimeDelta::seconds(30);
    store
        .record_quota(&snapshot(20, now + TimeDelta::minutes(5), observed_at))
        .unwrap();
    // Answered requests and ones still pending from before the snapshot are
    // not subtracted, as in reservation.
    store
        .log_request(Resource::Core, None, Some(200), now)
        .unwrap();
    store
        .log_request(
            Resource::Core,
            None,
            None,
            observed_at - TimeDelta::seconds(1),
        )
        .unwrap();
    // Nor are pending requests of another resource.
    store
        .log_request(Resource::Search, None, None, now)
        .unwrap();
    // One pending at the snapshot second is: 20 - 1 - 5.
    store
        .log_request(Resource::Core, None, None, observed_at)
        .unwrap();
    assert_eq!(
        store.usable(Resource::Core, RESERVE, now).unwrap(),
        Some(14)
    );
    assert_eq!(store.usable(Resource::Search, RESERVE, now).unwrap(), None);
}
