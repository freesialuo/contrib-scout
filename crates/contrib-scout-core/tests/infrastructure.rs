use chrono::{DateTime, Utc};
use contrib_scout_core::config::{parse_duration, Config};
use contrib_scout_core::coordinator::Resource;
use contrib_scout_core::envelope::{Envelope, ErrorInfo, Meta, SCHEMA};
use contrib_scout_core::gateway::{classify, Budget, Disposition};
use contrib_scout_core::models::Stance;
use contrib_scout_core::transport::fixture::Recorded;
use contrib_scout_core::transport::{ApiRequest, ApiResponse, FixtureTransport, Transport};
use contrib_scout_core::{not_implemented, ScoutError};
use serde_json::{json, Value};
use std::time::Duration;

#[test]
fn config_defaults_follow_the_design() {
    let config = Config::default();
    config.validate().unwrap();
    let day = Duration::from_secs(86_400);
    assert_eq!(config.mark_ttl(&Stance::Bans), 90 * day);
    assert_eq!(config.mark_ttl(&Stance::Restricts), 30 * day);
    assert_eq!(config.mark_ttl(&Stance::Disclose), 30 * day);
    assert_eq!(config.mark_ttl(&Stance::Welcomes), 14 * day);
    assert_eq!(config.mark_ttl(&Stance::NoneFound), 14 * day);
    assert_eq!(config.claim_lease(), 2 * day);
    let ttls = config.ttls();
    assert_eq!(ttls.issue_index, Duration::from_secs(3600));
    assert_eq!(ttls.issue_detail, Duration::from_secs(1800));
    assert_eq!(ttls.search, day);
    assert_eq!(ttls.repo, 7 * day);
    assert_eq!(config.reserves().get(Resource::Core), 500);
    assert_eq!(config.reserves().get(Resource::Search), 5);
}

#[test]
fn config_get_set() {
    let mut config = Config::default();
    config.set("claim_lease", "24h").unwrap();
    assert_eq!(config.claim_lease(), Duration::from_secs(86_400));
    config.set("reserve_core", "800").unwrap();
    assert_eq!(
        config.get("reserve_core").unwrap(),
        toml::Value::Integer(800)
    );
    config.set("transport", "http").unwrap();
    for (key, value) in [
        ("claim_lease", "soon"),
        ("reserve_core", "x"),
        ("nope", "1"),
        ("transport", "carrier"),
    ] {
        let error = config.set(key, value).unwrap_err();
        assert_eq!(
            ScoutError::find(&error).map(ScoutError::code),
            Some("usage"),
            "{key}={value}"
        );
    }
    assert!(parse_duration("7d").is_ok() && parse_duration("7").is_err());
}

#[test]
fn error_envelope() {
    let envelope = Envelope::failure(Meta::default(), &not_implemented("discover"));
    let value = serde_json::to_value(&envelope).unwrap();
    assert_eq!(value["schema"], SCHEMA);
    assert_eq!(value["data"], Value::Null);
    assert_eq!(value["error"]["code"], "not_implemented");
    assert_eq!(value["error"]["exit_code"], 1);
    assert_eq!(value["meta"]["reminders"], json!([]));
    let usage = ErrorInfo::from_error(&ScoutError::Usage("bad".into()).into());
    assert_eq!((usage.code.as_str(), usage.exit_code), ("usage", 2));
    let plain = ErrorInfo::from_error(&anyhow::anyhow!("boom"));
    assert_eq!((plain.code.as_str(), plain.exit_code), ("error", 1));
    let back: Envelope<Value> = serde_json::from_value(value).unwrap();
    assert_eq!(back.error.unwrap().code, "not_implemented");
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc()
}

#[test]
fn error_details_per_variant() {
    let reset = at("2026-11-25T13:00:00Z");
    let cases: Vec<(ScoutError, Option<Value>)> = vec![
        (
            ScoutError::NotImplemented {
                feature: "discover",
            },
            Some(json!({"feature": "discover"})),
        ),
        (ScoutError::Usage("bad".into()), None),
        (
            ScoutError::BudgetExhausted { limit: 7 },
            Some(json!({"limit": 7})),
        ),
        (
            ScoutError::QuotaReserved {
                resource: Resource::Core,
                remaining: 480,
                reserve: 500,
                reset_at: Some(reset),
            },
            Some(json!({
                "resource": "core",
                "remaining": 480,
                "reserve": 500,
                "reset_at": "2026-11-25T13:00:00Z",
            })),
        ),
        (
            ScoutError::QuotaReserved {
                resource: Resource::Search,
                remaining: 1,
                reserve: 5,
                reset_at: None,
            },
            Some(json!({
                "resource": "search",
                "remaining": 1,
                "reserve": 5,
                "reset_at": null,
            })),
        ),
        (
            ScoutError::WindowLimit {
                scope: Some(Resource::Search),
                window: "minute",
                limit: 30,
                used: 30,
            },
            Some(json!({
                "resource": "search",
                "scope": "search",
                "window": "minute",
                "limit": 30,
                "used": 30,
            })),
        ),
        (
            ScoutError::WindowLimit {
                scope: None,
                window: "hour",
                limit: 1500,
                used: 1499,
            },
            Some(json!({
                "resource": "all",
                "scope": "all_resources",
                "window": "hour",
                "limit": 1500,
                "used": 1499,
            })),
        ),
        (
            ScoutError::LiveRequired {
                what: "gate".into(),
            },
            Some(json!({"what": "gate"})),
        ),
        (
            ScoutError::NetworkUnavailable {
                message: "dns".into(),
            },
            None,
        ),
        (
            ScoutError::HttpStatus {
                status: 404,
                url: "https://api.github.com/repos/o/r".into(),
                retry_at: None,
            },
            Some(
                json!({"status": 404, "url": "https://api.github.com/repos/o/r", "retry_at": null}),
            ),
        ),
        (
            ScoutError::HttpStatus {
                status: 429,
                url: "https://api.github.com/repos/o/r".into(),
                retry_at: Some(reset),
            },
            Some(json!({
                "status": 429,
                "url": "https://api.github.com/repos/o/r",
                "retry_at": "2026-11-25T13:00:00Z",
            })),
        ),
        (
            ScoutError::NotFound {
                what: "claim for o/r#1".into(),
            },
            Some(json!({"what": "claim for o/r#1"})),
        ),
    ];
    for (error, details) in cases {
        assert_eq!(error.details(), details, "{error:?}");
        let hint = error.hint();
        assert!(!hint.is_empty(), "{error:?}");
    }
    assert!(ScoutError::BudgetExhausted { limit: 1 }
        .hint()
        .contains("--max-requests"));
    assert!(ScoutError::LiveRequired {
        what: "gate".into()
    }
    .hint()
    .contains("--offline"));
}

#[test]
fn http_status_hint_depends_on_the_status() {
    let error = |status, retry_at| ScoutError::HttpStatus {
        status,
        url: "https://api.github.com/repos/o/r".into(),
        retry_at,
    };
    let hint = |status| error(status, None).hint();
    let paused = |status| error(status, Some(at("2026-11-25T13:00:00Z"))).hint();
    for status in [500, 502, 503, 504] {
        assert!(hint(status).contains("GitHub is failing"), "{status}");
        assert!(!hint(status).contains("retry_after_secs"), "{status}");
        // A 5xx with Retry-After names the server's wait.
        assert!(paused(status).contains("GitHub is failing"), "{status}");
        assert!(paused(status).contains("retry_after_secs"), "{status}");
    }
    // A known pause: rate limited, wait retry_after_secs; never "your access".
    for status in [429, 403] {
        let text = paused(status);
        assert!(text.contains("rate limit"), "{status}: {text}");
        assert!(text.contains("retry_after_secs"), "{status}: {text}");
        assert!(!text.contains("your access"), "{status}: {text}");
    }
    // 429 is a rate limit even when no deadline is known.
    assert!(hint(429).contains("rate limit"));
    assert!(!hint(429).contains("retry_after_secs"));
    // A 403 the gateway did not pause for is a permission refusal.
    for status in [401, 403, 404, 410, 422] {
        let text = hint(status);
        assert!(text.contains("reference and your access"), "{status}");
        assert!(
            !text.contains("rate limit") && !text.contains("failing"),
            "{status}"
        );
    }
}

#[test]
fn gate_hints_never_suggest_offline() {
    let later = Some(at("2026-11-25T13:00:00Z"));
    // The four whose general hint offers the cache: for a gate it must not.
    let cache_offers = [
        ScoutError::BudgetExhausted { limit: 10 },
        ScoutError::QuotaReserved {
            resource: Resource::Core,
            remaining: 3,
            reserve: 500,
            reset_at: later,
        },
        ScoutError::WindowLimit {
            scope: None,
            window: "minute",
            limit: 1,
            used: 1,
        },
        ScoutError::HttpStatus {
            status: 429,
            url: "https://api.github.com/repos/o/r".into(),
            retry_at: later,
        },
        ScoutError::HttpStatus {
            status: 403,
            url: "https://api.github.com/repos/o/r".into(),
            retry_at: later,
        },
    ];
    for error in &cache_offers {
        assert!(error.hint().contains("--offline"), "{error:?}");
        let gate = error.gate_hint();
        assert!(!gate.contains("--offline"), "{error:?}: {gate}");
        assert!(gate.contains("gate"), "{error:?}: {gate}");
    }
    assert!(cache_offers[0].gate_hint().contains("--max-requests"));
    for error in &cache_offers[1..] {
        assert!(error.gate_hint().contains("retry_after_secs"), "{error:?}");
    }
    // Everything else keeps its general hint.
    for error in [
        ScoutError::NetworkUnavailable {
            message: "down".into(),
        },
        ScoutError::LiveRequired {
            what: "gate".into(),
        },
        ScoutError::HttpStatus {
            status: 403,
            url: "https://api.github.com/repos/o/r".into(),
            retry_at: None,
        },
        ScoutError::Usage("bad".into()),
    ] {
        assert_eq!(error.gate_hint(), error.hint(), "{error:?}");
    }

    // ErrorInfo::for_gate swaps only the hint.
    let error: anyhow::Error = cache_offers[1].clone().into();
    let now = at("2026-11-25T12:00:00Z");
    let general = ErrorInfo::from_error_at(&error, now);
    let gate = general.clone().for_gate(&error);
    assert_eq!(
        gate.hint.as_deref(),
        Some(cache_offers[1].gate_hint().as_ref())
    );
    assert_eq!(
        (
            gate.code,
            gate.exit_code,
            gate.details,
            gate.retry_after_secs
        ),
        (
            general.code,
            general.exit_code,
            general.details,
            general.retry_after_secs
        )
    );
    let plain = ErrorInfo::from_error(&anyhow::anyhow!("boom"));
    assert_eq!(plain.clone().for_gate(&anyhow::anyhow!("boom")), plain);
}

#[test]
fn http_status_retry_after_follows_the_known_deadline() {
    let now = at("2026-11-25T12:00:00Z");
    let error = |retry_at| ScoutError::HttpStatus {
        status: 429,
        url: "https://api.github.com/repos/o/r".into(),
        retry_at,
    };
    assert_eq!(
        error(Some(at("2026-11-25T12:10:00Z"))).retry_after(now),
        Some(600)
    );
    assert_eq!(
        error(Some(at("2026-11-25T12:00:00.000000001Z"))).retry_after(now),
        Some(1)
    );
    assert_eq!(
        error(Some(at("2026-11-25T11:59:00Z"))).retry_after(now),
        Some(0)
    );
    assert_eq!(error(None).retry_after(now), None);
    assert!(error(Some(at("2026-11-25T12:10:00Z")))
        .to_string()
        .contains("retry after 2026-11-25T12:10:00+00:00"));
    assert_eq!(
        error(None).to_string(),
        "https://api.github.com/repos/o/r returned HTTP 429"
    );
}

#[test]
fn error_retry_after() {
    let now = at("2026-11-25T12:00:00Z");
    let quota = |reset_at| ScoutError::QuotaReserved {
        resource: Resource::Core,
        remaining: 0,
        reserve: 500,
        reset_at,
    };
    assert_eq!(
        quota(Some(at("2026-11-25T12:15:00Z"))).retry_after(now),
        Some(900)
    );
    // Sub-second remainders round up so an agent never retries too early.
    assert_eq!(
        quota(Some(at("2026-11-25T12:00:00.250Z"))).retry_after(now),
        Some(1)
    );
    // A reset less than a millisecond away is still in the future: never 0.
    let late = at("2026-11-25T12:00:47.999796Z");
    assert_eq!(
        quota(Some(at("2026-11-25T12:00:48Z"))).retry_after(late),
        Some(1)
    );
    assert_eq!(
        quota(Some(at("2026-11-25T12:00:00.000000001Z"))).retry_after(now),
        Some(1)
    );
    // Only a reset at or before `now` is 0.
    assert_eq!(quota(Some(now)).retry_after(now), Some(0));
    assert_eq!(
        quota(Some(at("2026-11-25T11:00:00Z"))).retry_after(now),
        Some(0)
    );
    assert_eq!(quota(None).retry_after(now), None);
    let window = |window| ScoutError::WindowLimit {
        scope: None,
        window,
        limit: 1,
        used: 1,
    };
    assert_eq!(window("minute").retry_after(now), Some(60));
    assert_eq!(window("hour").retry_after(now), Some(3600));
    assert_eq!(window("fortnight").retry_after(now), None);
    for error in [
        ScoutError::BudgetExhausted { limit: 1 },
        ScoutError::NetworkUnavailable {
            message: "down".into(),
        },
        ScoutError::Usage("bad".into()),
    ] {
        assert_eq!(error.retry_after(now), None, "{error:?}");
    }
}

#[test]
fn error_envelope_carries_details() {
    let now = at("2026-11-25T12:00:00Z");
    let error: anyhow::Error = ScoutError::QuotaReserved {
        resource: Resource::Core,
        remaining: 3,
        reserve: 500,
        reset_at: Some(at("2026-11-25T12:01:30Z")),
    }
    .into();
    let error = error.context("gate start o/r#1");
    let meta = Meta {
        as_of: Some(now),
        ..Meta::default()
    };
    let value = serde_json::to_value(Envelope::failure(meta, &error)).unwrap();
    let info = &value["error"];
    assert_eq!(info["code"], "quota_reserved");
    assert_eq!(info["exit_code"], 1);
    assert_eq!(info["details"]["remaining"], 3);
    assert_eq!(info["details"]["resource"], "core");
    assert_eq!(info["retry_after_secs"], 90);
    assert!(info["hint"].as_str().unwrap().contains("--offline"));

    let direct = ErrorInfo::from_error_at(&error, now);
    assert_eq!(direct.retry_after_secs, Some(90));
    assert_eq!(direct.details, Some(value["error"]["details"].clone()));

    // Errors without structure keep the old three-field shape.
    let plain = serde_json::to_value(ErrorInfo::from_error(&anyhow::anyhow!("boom"))).unwrap();
    assert_eq!(
        plain,
        json!({"code": "error", "message": "boom", "exit_code": 1})
    );
    let usage = serde_json::to_value(ErrorInfo::from_error(
        &ScoutError::Usage("bad".into()).into(),
    ))
    .unwrap();
    assert!(usage.get("details").is_none() && usage.get("retry_after_secs").is_none());
    assert!(usage["hint"].is_string());
}

#[test]
fn old_error_json_still_deserializes() {
    let old = json!({
        "schema": "contrib-scout/v1",
        "meta": {},
        "data": null,
        "error": {"code": "network_unavailable", "message": "down", "exit_code": 1},
    });
    let envelope: Envelope<Value> = serde_json::from_value(old).unwrap();
    let error = envelope.error.unwrap();
    assert_eq!(error.code, "network_unavailable");
    assert_eq!(
        (error.details, error.retry_after_secs, error.hint),
        (None, None, None)
    );
}

#[test]
fn budget_and_classification() {
    let budget = Budget::new(2);
    budget.try_spend().unwrap();
    budget.try_spend().unwrap();
    assert_eq!(
        budget.try_spend().unwrap_err(),
        ScoutError::BudgetExhausted { limit: 2 }
    );
    assert_eq!(budget.remaining(), 0);
    assert_eq!(classify(&ApiResponse::new(200, "")), Disposition::Success);
    assert_eq!(
        classify(&ApiResponse::not_modified()),
        Disposition::NotModified
    );
    assert_eq!(classify(&ApiResponse::new(502, "")), Disposition::Retryable);
    assert_eq!(
        classify(&ApiResponse::new(403, "").header("Retry-After", "5")),
        Disposition::Retryable
    );
    assert_eq!(classify(&ApiResponse::new(404, "")), Disposition::Fatal);
}

#[test]
fn fixture_transport_scripts_and_records() {
    let fixture = FixtureTransport::new();
    fixture
        .expect_get(
            "/repos/o/r",
            ApiResponse::json(200, &json!({"name": "r"})).with_etag("W/\"abc\""),
        )
        .expect_get("/repos/o/r", ApiResponse::not_modified())
        .expect_graphql(ApiResponse::json(200, &json!({"data": {}})))
        .expect_network_down("/repos/o/r/issues/1");

    let first = fixture.get(&ApiRequest::get("/repos/o/r")).unwrap();
    assert_eq!(first.etag(), Some("W/\"abc\""));
    assert_eq!(first.json_body::<Value>().unwrap()["name"], "r");
    let second = fixture
        .get(&ApiRequest::get("/repos/o/r").etag(first.etag().map(String::from)))
        .unwrap();
    assert!(second.is_not_modified());
    fixture
        .graphql("query { viewer { login } }", &json!({}))
        .unwrap();
    let down = fixture
        .get(&ApiRequest::get("/repos/o/r/issues/1"))
        .unwrap_err();
    assert_eq!(
        ScoutError::find(&down).map(ScoutError::code),
        Some("network_unavailable")
    );
    fixture.assert_drained();

    let unexpected = fixture.get(&ApiRequest::get("/rate_limit")).unwrap_err();
    assert!(unexpected.to_string().contains("unexpected"));
    let requests = fixture.requests();
    assert_eq!(requests.len(), 5);
    match &requests[1] {
        Recorded::Get(request) => assert_eq!(request.if_none_match.as_deref(), Some("W/\"abc\"")),
        other => panic!("unexpected {other:?}"),
    }
    assert!(matches!(requests[2], Recorded::Graphql { .. }));

    let mismatched = FixtureTransport::new();
    mismatched.expect_get("/a", ApiResponse::new(200, ""));
    assert!(mismatched.get(&ApiRequest::get("/b")).is_err());
}

#[test]
fn a_refusal_is_a_usage_error_with_its_own_hint() {
    let error = ScoutError::Refused {
        message: "cannot confirm the mark on o/r".into(),
        hint: "re-read it and record the mark again with `policy set`",
    };
    assert_eq!(error.code(), "usage");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(error.details(), None);
    assert_eq!(error.to_string(), "cannot confirm the mark on o/r");
    assert_eq!(
        error.hint(),
        "re-read it and record the mark again with `policy set`"
    );
    assert_eq!(error.gate_hint(), error.hint());
    let info = ErrorInfo::from_error(&error.clone().into());
    assert_eq!(info.code, "usage");
    assert_eq!(info.exit_code, 2);
    assert_eq!(info.hint.as_deref(), Some(error.hint().as_ref()));
}
