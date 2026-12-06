//! Server-requested pauses shared across handles on one database file (§9).
//! Separate `Store` / `Gateway` pairs stand in for separate agent processes;
//! sleeps are recorded (with how many requests had been sent at that moment)
//! instead of slept, so a recorded pause has not really passed afterwards.

use chrono::{DateTime, TimeDelta, Utc};
use contrib_scout_core::config::{QuotaReserves, WindowLimits};
use contrib_scout_core::coordinator::{Coordinator, Resource, SqliteCoordinator, MAX_SHARED_PAUSE};
use contrib_scout_core::gateway::{Budget, Gateway, HostPolicy};
use contrib_scout_core::store::{SharedStore, Store};
use contrib_scout_core::transport::{ApiRequest, ApiResponse, FixtureTransport};
use contrib_scout_core::ScoutError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn temp_db(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!(
            "{name}-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            Utc::now().timestamp_nanos_opt().unwrap()
        ))
        .join("scout.db")
}

/// One simulated agent process.
struct Agent {
    fixture: Arc<FixtureTransport>,
    store: SharedStore,
    coordinator: Arc<SqliteCoordinator>,
    /// (sleep, requests this agent had sent when it slept)
    sleeps: Arc<Mutex<Vec<(Duration, usize)>>>,
    gateway: Gateway,
}

fn agent(path: &Path, who: &str, policy: HostPolicy) -> Agent {
    let fixture = Arc::new(FixtureTransport::new());
    let store = Store::open(path).unwrap().shared();
    let coordinator = Arc::new(SqliteCoordinator::new(
        Arc::clone(&store),
        who.parse().unwrap(),
        QuotaReserves {
            core: 500,
            search: 5,
            graphql: 500,
        },
        WindowLimits {
            per_minute: 1000,
            per_hour: 10_000,
            search_per_minute: 100,
        },
    ));
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&sleeps);
    let counter = Arc::clone(&fixture);
    let gateway = Gateway::new(fixture.clone(), policy, Budget::new(20))
        .with_coordinator(coordinator.clone())
        .with_sleep(Arc::new(move |d| {
            log.lock().unwrap().push((d, counter.request_count()))
        }));
    Agent {
        fixture,
        store,
        coordinator,
        sleeps,
        gateway,
    }
}

impl Agent {
    fn sleeps(&self) -> Vec<(Duration, usize)> {
        self.sleeps.lock().unwrap().clone()
    }

    fn logged(&self) -> u32 {
        self.store
            .lock()
            .unwrap()
            .requests_since(None, Utc::now() - TimeDelta::minutes(1))
            .unwrap()
    }
}

fn status_of(error: &anyhow::Error) -> Option<u16> {
    match ScoutError::find(error) {
        Some(ScoutError::HttpStatus { status, .. }) => Some(*status),
        _ => None,
    }
}

fn ok() -> ApiResponse {
    ApiResponse::new(200, "{}")
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Unix seconds of `t`, rounded up (the store's resolution).
fn ceil(t: DateTime<Utc>) -> i64 {
    t.timestamp() + i64::from(t.timestamp_subsec_nanos() > 0)
}

fn retry_at_of(error: &anyhow::Error) -> Option<DateTime<Utc>> {
    match ScoutError::find(error) {
        Some(ScoutError::HttpStatus { retry_at, .. }) => *retry_at,
        _ => None,
    }
}

#[test]
fn a_peer_failing_fast_reports_the_shared_deadline() {
    let path = temp_db("pause-deadline");
    let a = agent(&path, "agent-a", HostPolicy::default());
    let b = agent(&path, "agent-b", HostPolicy::default());

    a.fixture
        .expect_any_get(ApiResponse::new(429, "later").header("retry-after", "600"));
    a.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
    let stored = a
        .store
        .lock()
        .unwrap()
        .rate_pause(Resource::Core, Utc::now())
        .unwrap()
        .expect("A shares its pause");

    // B never received a response: its deadline is exactly the stored one.
    let error = b.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
    assert_eq!(status_of(&error), Some(429), "{error:#}");
    assert_eq!(retry_at_of(&error), Some(stored.blocked_until));
    assert_eq!(b.fixture.request_count(), 0);
    let now = Utc::now();
    let info = contrib_scout_core::envelope::ErrorInfo::from_error_at(&error, now);
    let wait = info.retry_after_secs.expect("retry_after_secs is set");
    assert!((599..=601).contains(&wait), "{wait}");

    // A pause another agent recorded directly (no response here) is reported
    // too, and a peer's later extension moves the deadline.
    let further = Utc::now() + TimeDelta::seconds(900);
    a.coordinator.pause(Resource::Core, further, 403).unwrap();
    let error = b.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
    assert_eq!(status_of(&error), Some(403), "{error:#}");
    assert_eq!(
        retry_at_of(&error).map(|at| at.timestamp()),
        Some(ceil(further))
    );
}

/// A transport whose response arrives after a peer agent stored a pause:
/// the peer's write happens while this agent's request is in flight.
struct PeerPausesMeanwhile {
    peer: Arc<SqliteCoordinator>,
    until: DateTime<Utc>,
    response: ApiResponse,
}

impl contrib_scout_core::transport::Transport for PeerPausesMeanwhile {
    fn name(&self) -> &'static str {
        "peer-pauses-meanwhile"
    }

    fn get(&self, _request: &ApiRequest) -> anyhow::Result<ApiResponse> {
        self.peer.pause(Resource::Core, self.until, 429)?;
        Ok(self.response.clone())
    }

    fn graphql(&self, _query: &str, _variables: &serde_json::Value) -> anyhow::Result<ApiResponse> {
        unreachable!("REST only")
    }
}

#[test]
fn a_longer_peer_pause_stored_meanwhile_is_the_reported_deadline() {
    let path = temp_db("pause-race");
    let peer = agent(&path, "agent-p", HostPolicy::default());
    let until = Utc::now() + TimeDelta::seconds(600);
    let store = Store::open(&path).unwrap().shared();
    let coordinator = Arc::new(SqliteCoordinator::new(
        Arc::clone(&store),
        "agent-b".parse().unwrap(),
        QuotaReserves {
            core: 500,
            search: 5,
            graphql: 500,
        },
        WindowLimits {
            per_minute: 1000,
            per_hour: 10_000,
            search_per_minute: 100,
        },
    ));
    let transport = Arc::new(PeerPausesMeanwhile {
        peer: Arc::clone(&peer.coordinator),
        until,
        // This agent's own answer: the header-less one-minute pause.
        response: ApiResponse::new(429, "too many requests"),
    });
    let gateway = Gateway::new(transport, HostPolicy::default(), Budget::new(5))
        .with_coordinator(coordinator)
        .with_sleep(Arc::new(|_| {}));

    let error = gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
    assert_eq!(status_of(&error), Some(429), "{error:#}");
    // Not now + 60s: the peer's 600s pause is the one in force.
    let reported = retry_at_of(&error).expect("a deadline is known");
    assert_eq!(reported.timestamp(), ceil(until), "{reported} vs {until}");
}

#[test]
fn retry_after_seen_by_one_agent_is_waited_out_by_another() {
    let path = temp_db("pause-wait");
    let a = agent(&path, "agent-a", HostPolicy::default());
    let b = agent(&path, "agent-b", HostPolicy::default());

    a.fixture
        .expect_any_get(ApiResponse::new(429, "slow down").header("retry-after", "20"));
    a.fixture.expect_any_get(ok());
    let before = Utc::now();
    assert_eq!(
        a.gateway
            .send(&ApiRequest::get("/repos/o/r"))
            .unwrap()
            .status,
        200
    );
    let stored = a
        .store
        .lock()
        .unwrap()
        .rate_pause(Resource::Core, Utc::now())
        .unwrap()
        .expect("A shares its pause");
    assert_eq!(stored.status, 429);
    let until = stored.blocked_until.timestamp();
    assert!(
        until >= ceil(before + TimeDelta::seconds(20))
            && until <= ceil(Utc::now() + TimeDelta::seconds(20)),
        "{stored:?}"
    );

    // B (its own connection, no in-memory pause) waits the pause out before
    // sending anything, then sends once.
    b.fixture.expect_any_get(ok());
    assert_eq!(
        b.gateway
            .send(&ApiRequest::get("/repos/o/r"))
            .unwrap()
            .status,
        200
    );
    let sleeps = b.sleeps();
    assert_eq!(sleeps.len(), 1, "{sleeps:?}");
    assert!(
        sleeps[0].0 > secs(18) && sleeps[0].0 <= secs(21),
        "{sleeps:?}"
    );
    assert_eq!(sleeps[0].1, 0, "B slept before its first request");
    assert_eq!(b.fixture.request_count(), 1);

    // The pause is per resource: search is not held up.
    b.fixture.expect_any_get(ok());
    b.gateway
        .send(&ApiRequest::get("/search/issues?q=x"))
        .unwrap();
    assert_eq!(b.sleeps().len(), 1, "{:?}", b.sleeps());
}

#[test]
fn a_pause_of_exactly_max_retry_wait_is_waited_by_every_agent() {
    // The stored pause is rounded up to the second; reading it back must not
    // turn a 30s wait (== max_retry_wait) into a fail-fast, neither for A nor
    // for a peer that only sees the stored value.
    let path = temp_db("pause-boundary");
    let a = agent(&path, "agent-a", HostPolicy::default());
    let b = agent(&path, "agent-b", HostPolicy::default());
    a.fixture
        .expect_any_get(ApiResponse::new(429, "slow down").header("retry-after", "30"));
    a.fixture.expect_any_get(ok());
    assert_eq!(
        a.gateway
            .send(&ApiRequest::get("/repos/o/r"))
            .unwrap()
            .status,
        200
    );
    // A waits rather than failing fast; it waits out the stored deadline
    // (its own 30s rounded up to the next whole second, so at most 31s).
    let sleeps = a.sleeps();
    assert_eq!(sleeps.len(), 1, "{sleeps:?}");
    assert!(
        sleeps[0].0 > secs(29) && sleeps[0].0 <= secs(31),
        "{sleeps:?}"
    );

    // B reads the rounded-up value (up to 31s away) and still waits.
    b.fixture.expect_any_get(ok());
    assert_eq!(
        b.gateway
            .send(&ApiRequest::get("/repos/o/r"))
            .unwrap()
            .status,
        200
    );
    let sleeps = b.sleeps();
    assert_eq!(sleeps.len(), 1, "{sleeps:?}");
    assert!(
        sleeps[0].0 > secs(28) && sleeps[0].0 <= secs(31),
        "{sleeps:?}"
    );
    assert_eq!(sleeps[0].1, 0);

    // Beyond the rounding it is a real excess: a 33s pause fails fast for B.
    let path = temp_db("pause-boundary-over");
    let b = agent(&path, "agent-b", HostPolicy::default());
    b.coordinator
        .pause(Resource::Core, Utc::now() + TimeDelta::seconds(33), 429)
        .unwrap();
    let error = b.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
    assert_eq!(status_of(&error), Some(429), "{error:#}");
    assert_eq!(b.fixture.request_count(), 0);
}

#[test]
fn a_peer_extension_under_a_second_is_still_honoured() {
    // A holds a pause it adopted from the store (a whole second, S). A peer
    // then extends it by half a second, stored rounded up to S + 1. A must
    // not send before S + 1, although that is "only" one second later.
    let path = temp_db("pause-sub-second");
    let a = agent(&path, "agent-a", HostPolicy::default());
    let peer = agent(&path, "agent-p", HostPolicy::default());
    let stored = |agent: &Agent| {
        agent
            .store
            .lock()
            .unwrap()
            .rate_pause(Resource::Core, Utc::now())
            .unwrap()
            .unwrap()
            .blocked_until
    };
    peer.coordinator
        .pause(Resource::Core, Utc::now() + TimeDelta::seconds(10), 429)
        .unwrap();
    let first = stored(&peer);
    a.fixture.expect_any_get(ok());
    a.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap();
    assert_eq!(a.sleeps().len(), 1, "{:?}", a.sleeps());

    peer.coordinator
        .pause(Resource::Core, first + TimeDelta::milliseconds(500), 403)
        .unwrap();
    let extended = stored(&peer);
    assert_eq!(extended, first + TimeDelta::seconds(1));

    a.fixture.expect_any_get(ok());
    let before = Utc::now();
    a.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap();
    let returned = Utc::now();
    let (slept, sent) = *a.sleeps().last().unwrap();
    assert_eq!(a.sleeps().len(), 2, "{:?}", a.sleeps());
    assert_eq!(sent, 1, "A slept before its second request");
    // The sleep is recorded, not slept, and the gateway computed its length
    // at some instant t with before <= t <= returned. Honouring the
    // extension gives slept = extended - t >= extended - returned; dropping
    // it gives slept = extended - 1s - t <= extended - 1s - before. The two
    // ranges are disjoint only while the call took under a second, so a
    // slower run cannot tell them apart and proves nothing either way.
    let slept = TimeDelta::from_std(slept).unwrap();
    if returned - before >= TimeDelta::seconds(1) {
        eprintln!(
            "inconclusive: send took {}, too long to judge",
            returned - before
        );
        return;
    }
    assert!(
        slept >= extended - returned,
        "A slept {slept} from between {before} and {returned}: it wakes before the peer's pause ends at {extended}"
    );
}

#[test]
fn long_pause_makes_other_agents_fail_fast_without_sending_or_logging() {
    let path = temp_db("pause-fail-fast");
    let a = agent(&path, "agent-a", HostPolicy::default());
    let b = agent(&path, "agent-b", HostPolicy::default());

    a.fixture
        .expect_any_get(ApiResponse::new(429, "later").header("retry-after", "600"));
    let error = a.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
    assert_eq!(status_of(&error), Some(429), "{error:#}");
    assert_eq!(a.logged(), 1);

    // B fails exactly as A's own later calls do: same error, no request, no
    // sleep, budget refunded, and its reservation row is gone again.
    for gateway in [&b.gateway, &a.gateway] {
        let error = gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
        assert_eq!(status_of(&error), Some(429), "{error:#}");
    }
    assert_eq!(b.fixture.request_count(), 0);
    assert_eq!(a.fixture.request_count(), 1);
    assert!(b.sleeps().is_empty(), "{:?}", b.sleeps());
    assert_eq!(b.gateway.budget.used(), 0);
    assert_eq!(b.logged(), 1, "a refused request leaves no request_log row");
    let in_flight: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM request_log WHERE status IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(in_flight, 0);

    // Exhausted primary quota (`x-ratelimit-reset`) on GraphQL is shared too.
    // (No `x-ratelimit-limit`, so no quota snapshot: with one, B would be
    // refused earlier by the quota reserve instead.)
    let reset = (Utc::now() + TimeDelta::minutes(20))
        .timestamp()
        .to_string();
    a.fixture.expect_graphql(
        ApiResponse::new(403, "rate limited")
            .header("x-ratelimit-remaining", "0")
            .header("x-ratelimit-reset", &reset),
    );
    let error = a
        .gateway
        .graphql("{ viewer { login } }", &serde_json::json!({}))
        .unwrap_err();
    assert_eq!(status_of(&error), Some(403), "{error:#}");
    let error = b
        .gateway
        .graphql("{ viewer { login } }", &serde_json::json!({}))
        .unwrap_err();
    assert_eq!(status_of(&error), Some(403), "{error:#}");
    assert_eq!(b.fixture.request_count(), 0);
}

#[test]
fn header_less_rate_limit_shares_the_one_minute_pause() {
    for (status, body) in [
        (429, "too many requests"),
        (
            403,
            r#"{"message":"You have exceeded a Secondary Rate Limit. Please wait."}"#,
        ),
    ] {
        let path = temp_db("pause-minute");
        let a = agent(&path, "agent-a", HostPolicy::default());
        let b = agent(&path, "agent-b", HostPolicy::default());
        let patient = agent(
            &path,
            "agent-c",
            HostPolicy {
                max_retry_wait: secs(120),
                ..HostPolicy::default()
            },
        );
        a.fixture.expect_any_get(ApiResponse::new(status, body));
        let error = a.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
        assert_eq!(status_of(&error), Some(status), "{error:#}");

        // 60s > B's max_retry_wait (30s): fail fast with the same status.
        let error = b.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap_err();
        assert_eq!(status_of(&error), Some(status), "{status}: {error:#}");
        assert_eq!(b.fixture.request_count(), 0, "{status}");

        // C allows two minutes: it waits the minute out, then sends.
        patient.fixture.expect_any_get(ok());
        patient
            .gateway
            .send(&ApiRequest::get("/repos/o/r"))
            .unwrap();
        let sleeps = patient.sleeps();
        assert_eq!(sleeps.len(), 1, "{status}: {sleeps:?}");
        assert!(
            sleeps[0].0 > secs(58) && sleeps[0].0 <= secs(61),
            "{sleeps:?}"
        );
        assert_eq!(sleeps[0].1, 0, "{status}");
        assert_eq!(a.logged(), 2, "{status}: A's 429 and C's request");
    }
}

#[test]
fn expired_pause_is_ignored_and_cleared() {
    let path = temp_db("pause-expired");
    let b = agent(&path, "agent-b", HostPolicy::default());
    let then = Utc::now() - TimeDelta::seconds(30);
    b.store
        .lock()
        .unwrap()
        .record_pause(Resource::Core, then + TimeDelta::seconds(20), 429, then)
        .unwrap();
    b.fixture.expect_any_get(ok());
    b.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap();
    assert!(b.sleeps().is_empty(), "{:?}", b.sleeps());
    assert_eq!(b.fixture.request_count(), 1);

    // Store level: a pause stops applying once its instant has passed, and
    // the next reservation after that deletes the row.
    let now = Utc::now();
    let mut store = b.store.lock().unwrap();
    store
        .record_pause(Resource::Search, now + TimeDelta::seconds(5), 403, now)
        .unwrap();
    assert!(store.rate_pause(Resource::Search, now).unwrap().is_some());
    let later = now + TimeDelta::seconds(6);
    assert!(store.rate_pause(Resource::Search, later).unwrap().is_none());
    let windows = WindowLimits {
        per_minute: 100,
        per_hour: 100,
        search_per_minute: 100,
    };
    let reserved = store
        .reserve_requests(Resource::Search, 1, None, 0, windows, later)
        .unwrap();
    assert_eq!(reserved.pause, None);
    assert!(store.rate_pause(Resource::Search, now).unwrap().is_none());
    assert!(store.rate_pauses(now).unwrap().is_empty());
}

#[test]
fn a_shorter_pause_never_shortens_a_stored_one() {
    let path = temp_db("pause-monotonic");
    let a = agent(&path, "agent-a", HostPolicy::default());
    let b = agent(&path, "agent-b", HostPolicy::default());
    a.fixture
        .expect_any_get(ApiResponse::new(429, "later").header("retry-after", "600"));
    assert!(a.gateway.send(&ApiRequest::get("/repos/o/r")).is_err());
    let read = || {
        b.store
            .lock()
            .unwrap()
            .rate_pause(Resource::Core, Utc::now())
            .unwrap()
            .unwrap()
    };
    let long = read();

    // Another agent's shorter pause (any status) leaves it alone.
    b.coordinator
        .pause(Resource::Core, Utc::now() + TimeDelta::seconds(5), 403)
        .unwrap();
    assert_eq!(read(), long);

    // A longer one extends it and records its status.
    let further = Utc::now() + TimeDelta::seconds(900);
    b.coordinator.pause(Resource::Core, further, 403).unwrap();
    let extended = read();
    assert_eq!(extended.blocked_until.timestamp(), ceil(further));
    assert_eq!(extended.status, 403);
}

#[test]
fn far_future_pauses_are_bounded() {
    let path = temp_db("pause-skew");
    let b = agent(&path, "agent-b", HostPolicy::default());
    let max = TimeDelta::from_std(MAX_SHARED_PAUSE).unwrap();
    let absurd = |days: i64| {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO rate_pauses (resource, blocked_until, status, set_at)
                 VALUES ('core', ?1, 429, ?2)
                 ON CONFLICT(resource) DO UPDATE SET blocked_until = excluded.blocked_until",
                rusqlite::params![
                    (Utc::now() + TimeDelta::days(days)).timestamp(),
                    Utc::now().timestamp()
                ],
            )
            .unwrap();
    };

    // A stored pause ten days out (a peer's clock far ahead, or a damaged
    // row) is ignored: B sends normally, and the row is cleared.
    absurd(10);
    assert!(b
        .store
        .lock()
        .unwrap()
        .rate_pause(Resource::Core, Utc::now())
        .unwrap()
        .is_none());
    b.fixture.expect_any_get(ok());
    b.gateway.send(&ApiRequest::get("/repos/o/r")).unwrap();
    assert!(b.sleeps().is_empty(), "{:?}", b.sleeps());
    let rows: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM rate_pauses", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);

    // A real but out-of-range value replaces an absurd one.
    absurd(10);
    let soon = Utc::now() + TimeDelta::seconds(10);
    b.coordinator.pause(Resource::Core, soon, 429).unwrap();
    let mut store = b.store.lock().unwrap();
    let now = Utc::now();
    assert_eq!(
        store
            .rate_pause(Resource::Core, now)
            .unwrap()
            .unwrap()
            .blocked_until
            .timestamp(),
        ceil(soon)
    );

    // A pause asked for beyond the bound is stored clamped to it, so it is
    // honoured (for at most MAX_SHARED_PAUSE) rather than ignored.
    store
        .record_pause(Resource::Search, now + TimeDelta::days(1), 429, now)
        .unwrap();
    let clamped = store.rate_pause(Resource::Search, now).unwrap().unwrap();
    assert_eq!(clamped.blocked_until.timestamp(), ceil(now + max));
}

#[test]
fn gateway_without_coordinator_keeps_its_pause_to_itself() {
    let path = temp_db("pause-local");
    let fixture = Arc::new(FixtureTransport::new());
    let gateway = Gateway::new(fixture.clone(), HostPolicy::default(), Budget::new(5))
        .with_cache(Store::open(&path).unwrap().shared())
        .with_sleep(Arc::new(|_| {}));
    fixture.expect_any_get(ApiResponse::new(429, "later").header("retry-after", "600"));
    assert!(gateway.send(&ApiRequest::get("/repos/o/r")).is_err());
    assert!(gateway.send(&ApiRequest::get("/repos/o/r")).is_err());
    assert_eq!(fixture.request_count(), 1);
    let store = Store::open(&path).unwrap();
    assert!(store.rate_pauses(Utc::now()).unwrap().is_empty());
}
