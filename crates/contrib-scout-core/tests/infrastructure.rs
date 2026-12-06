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
                resource: Resource::Search,
                window: "minute",
                limit: 30,
            },
            Some(json!({"resource": "search", "window": "minute", "limit": 30})),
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
            },
            Some(json!({"status": 404, "url": "https://api.github.com/repos/o/r"})),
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
    let hint = |status| {
        ScoutError::HttpStatus {
            status,
            url: "https://api.github.com/repos/o/r".into(),
        }
        .hint()
    };
    for status in [500, 502, 503, 504] {
        assert!(hint(status).contains("GitHub is failing"), "{status}");
    }
    for status in [429, 403] {
        assert!(hint(status).contains("rate limit"), "{status}");
    }
    for status in [401, 404, 410, 422] {
        let text = hint(status);
        assert!(text.contains("reference and your access"), "{status}");
        assert!(
            !text.contains("rate limit") && !text.contains("failing"),
            "{status}"
        );
    }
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
        resource: Resource::Core,
        window,
        limit: 1,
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
