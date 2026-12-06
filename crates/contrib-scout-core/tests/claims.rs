//! Claim service: acquire, renew, release, list, expiry (§9).

use chrono::Utc;
use contrib_scout_core::claims::ClaimService;
use contrib_scout_core::config::Config;
use contrib_scout_core::coordinator::SqliteCoordinator;
use contrib_scout_core::models::{Claim, ClaimOutcome, ClaimStatus};
use contrib_scout_core::store::claims::Recovery;
use contrib_scout_core::store::{SharedStore, Store};
use contrib_scout_core::{AgentId, IssueRef, ScoutError};
use std::sync::Arc;
use std::time::Duration;

fn agent(id: &str) -> AgentId {
    id.parse().unwrap()
}

fn issue(number: u64) -> IssueRef {
    format!("o/r#{number}").parse().unwrap()
}

fn service(store: &SharedStore, lease: Duration) -> ClaimService {
    let coordinator = Arc::new(SqliteCoordinator::from_config(
        store.clone(),
        agent("a1"),
        &Config::default(),
    ));
    ClaimService::new(coordinator, store.clone(), lease)
}

const DAY: Duration = Duration::from_secs(86_400);

#[test]
fn acquire_renew_release_and_list() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let a1 = agent("a1");
    let a2 = agent("a2");

    let ClaimOutcome::Acquired { claim } = claims.acquire(&issue(1), &a1).unwrap() else {
        panic!("expected a new claim")
    };
    assert_eq!(claim.status, ClaimStatus::Active);
    assert!(matches!(
        claims.acquire(&issue(1), &a1).unwrap(),
        ClaimOutcome::Renewed { .. }
    ));
    let ClaimOutcome::HeldByOther { claim: held } = claims.acquire(&issue(1), &a2).unwrap() else {
        panic!("a2 must not take a1's claim")
    };
    assert_eq!(held.agent, a1);
    claims.acquire(&issue(2), &a2).unwrap();

    assert_eq!(claims.list(None).unwrap().len(), 2);
    let mine = claims.list(Some(&a1)).unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].issue, issue(1));
    assert_eq!(claims.held_by(&issue(1), &a1).unwrap().unwrap().agent, a1);
    assert!(claims.held_by(&issue(1), &a2).unwrap().is_none());

    let renewed = claims.renew(&issue(1), &a1).unwrap();
    assert_eq!(renewed.claimed_at, claim.claimed_at);
    assert!(renewed.lease_until >= claim.lease_until);
    let with_branch = claims.record_branch(&issue(1), &a1, "fix-1").unwrap();
    assert_eq!(with_branch.branch.as_deref(), Some("fix-1"));
    assert_eq!(
        claims
            .held_by(&issue(1), &a1)
            .unwrap()
            .unwrap()
            .branch
            .as_deref(),
        Some("fix-1")
    );

    // Renewing someone else's claim, or none, is NotFound.
    for (number, who) in [(1, &a2), (3, &a1)] {
        let error = claims.renew(&issue(number), who).unwrap_err();
        assert!(matches!(
            ScoutError::find(&error),
            Some(ScoutError::NotFound { .. })
        ));
    }

    assert!(!claims.release(&issue(1), &a2).unwrap());
    assert!(claims.release(&issue(1), &a1).unwrap());
    assert!(!claims.release(&issue(1), &a1).unwrap());
    assert!(claims.active(&issue(1)).unwrap().is_none());
    // Released issues can be claimed by another agent.
    assert!(matches!(
        claims.acquire(&issue(1), &a2).unwrap(),
        ClaimOutcome::Acquired { .. }
    ));
}

fn is_error(error: &anyhow::Error, check: fn(&ScoutError) -> bool) -> bool {
    ScoutError::find(error).is_some_and(check)
}

const PR: &str = "https://github.com/o/r/pull/9";

#[test]
fn submit_by_holder_marks_submitted_and_extends_the_lease() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let a1 = agent("a1");
    let ClaimOutcome::Acquired { claim } = claims.acquire(&issue(1), &a1).unwrap() else {
        panic!("expected a new claim")
    };
    claims.record_branch(&issue(1), &a1, "fix-1").unwrap();

    let before = chrono::Utc::now();
    let submitted = claims.submit(&issue(1), &a1, PR).unwrap();
    assert_eq!(submitted.status, ClaimStatus::Submitted);
    assert_eq!(submitted.pr_url.as_deref(), Some(PR));
    assert_eq!(submitted.claimed_at, claim.claimed_at);
    assert_eq!(submitted.branch.as_deref(), Some("fix-1"));
    // The lease restarts at submit time: now + claim_lease (second precision).
    let expected = before + chrono::TimeDelta::days(1);
    assert!(
        (submitted.lease_until - expected).num_seconds().abs() <= 2,
        "{submitted:?}"
    );

    // Stored as submitted; still the issue's live claim, still listed by default.
    let held = claims.held_by(&issue(1), &a1).unwrap().unwrap();
    assert_eq!(held, submitted);
    assert_eq!(claims.list(None).unwrap(), std::slice::from_ref(&submitted));
    assert_eq!(claims.list(Some(&a1)).unwrap().len(), 1);

    // Submitting again (e.g. the PR was reopened elsewhere) updates the URL.
    let again = claims
        .submit(&issue(1), &a1, "https://github.com/o/r/pull/10")
        .unwrap();
    assert_eq!(again.status, ClaimStatus::Submitted);
    assert_eq!(
        again.pr_url.as_deref(),
        Some("https://github.com/o/r/pull/10")
    );
}

#[test]
fn submit_requires_the_held_claim() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    claims.acquire(&issue(1), &agent("a1")).unwrap();
    // Another agent's claim, or no claim at all, is NotFound (exit 1), like renew.
    for (number, who) in [(1, "a2"), (2, "a1")] {
        let error = claims.submit(&issue(number), &agent(who), PR).unwrap_err();
        assert!(
            is_error(&error, |e| matches!(e, ScoutError::NotFound { .. })),
            "{error:#}"
        );
    }
    // Nothing changed for the holder.
    let held = claims.held_by(&issue(1), &agent("a1")).unwrap().unwrap();
    assert_eq!(held.status, ClaimStatus::Active);
    assert_eq!(held.pr_url, None);

    // A released or expired claim cannot be submitted.
    assert!(claims.release(&issue(1), &agent("a1")).unwrap());
    assert!(claims.submit(&issue(1), &agent("a1"), PR).is_err());
    let lapsed = service(&store, Duration::ZERO);
    lapsed.acquire(&issue(3), &agent("a1")).unwrap();
    assert!(claims.submit(&issue(3), &agent("a1"), PR).is_err());
}

#[test]
fn pr_urls_are_validated_and_canonicalized() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    claims.acquire(&issue(1), &agent("a1")).unwrap();
    for bad in [
        "",
        "not a url",
        "http://github.com/o/r/pull/9",
        "https://gitlab.com/o/r/pull/9",
        "https://github.com.evil.example/o/r/pull/9",
        "https://user@github.com/o/r/pull/9",
        "https://github.com:8443/o/r/pull/9",
        "https://github.com/o/r/issues/9",
        "https://github.com/o/r/pull",
        "https://github.com/o/r/pull/abc",
        "https://github.com/o/r/pull/0",
        "https://github.com/o/r/pull/-1",
        "https://github.com/o/pull/9",
        "https://github.com/o/r/pulls/9",
        "https://github.com/-bad/r/pull/9",
    ] {
        let error = claims.submit(&issue(1), &agent("a1"), bad).unwrap_err();
        assert!(
            is_error(&error, |e| matches!(e, ScoutError::Usage(_))),
            "{bad:?}: {error:#}"
        );
    }
    assert_eq!(
        claims
            .held_by(&issue(1), &agent("a1"))
            .unwrap()
            .unwrap()
            .status,
        ClaimStatus::Active
    );
    // Validation comes first: a bad URL is a usage error even without a claim.
    let error = claims
        .submit(&issue(5), &agent("a9"), "ftp://x")
        .unwrap_err();
    assert!(is_error(&error, |e| matches!(e, ScoutError::Usage(_))));

    // Browser URLs are reduced to the canonical PR URL; the PR may live in
    // another repository (not required to be the issue's).
    for (input, canonical) in [
        (
            "https://GitHub.com/o/r/pull/9/files?w=1#diff",
            "https://github.com/o/r/pull/9",
        ),
        (
            "https://github.com/o/r/pull/9/",
            "https://github.com/o/r/pull/9",
        ),
        (
            "https://www.github.com/o/r/pull/9",
            "https://github.com/o/r/pull/9",
        ),
        (
            " https://github.com/other/tool/pull/12 ",
            "https://github.com/other/tool/pull/12",
        ),
    ] {
        let claim = claims.submit(&issue(1), &agent("a1"), input).unwrap();
        assert_eq!(claim.pr_url.as_deref(), Some(canonical), "{input:?}");
    }
}

#[test]
fn submitted_claim_blocks_other_agents_and_keeps_holder_rights() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let (a1, a2) = (agent("a1"), agent("a2"));
    claims.acquire(&issue(1), &a1).unwrap();
    claims.submit(&issue(1), &a1, PR).unwrap();

    let ClaimOutcome::HeldByOther { claim } = claims.acquire(&issue(1), &a2).unwrap() else {
        panic!("a submitted claim must keep blocking other agents")
    };
    assert_eq!(claim.agent, a1);
    assert_eq!(claim.status, ClaimStatus::Submitted);
    assert!(claims.renew(&issue(1), &a2).is_err());
    assert!(!claims.release(&issue(1), &a2).unwrap());

    // The holder: `gate start` again renews and keeps it submitted.
    let ClaimOutcome::Renewed { claim } = claims.acquire(&issue(1), &a1).unwrap() else {
        panic!("holder renews")
    };
    assert_eq!(claim.status, ClaimStatus::Submitted);
    assert_eq!(claim.pr_url.as_deref(), Some(PR));
    let renewed = claims.renew(&issue(1), &a1).unwrap();
    assert_eq!(renewed.status, ClaimStatus::Submitted);
    assert_eq!(renewed.pr_url.as_deref(), Some(PR));
    let branch = claims.record_branch(&issue(1), &a1, "fix-1").unwrap();
    assert_eq!(branch.status, ClaimStatus::Submitted);
    assert_eq!(branch.pr_url.as_deref(), Some(PR));

    // Release works on a submitted claim; the issue is then free.
    assert!(claims.release(&issue(1), &a1).unwrap());
    assert!(claims.active(&issue(1)).unwrap().is_none());
    assert!(matches!(
        claims.acquire(&issue(1), &a2).unwrap(),
        ClaimOutcome::Acquired { .. }
    ));
    let released = claims
        .list_status(Some(&a1), &ClaimStatus::Released)
        .unwrap();
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].pr_url.as_deref(), Some(PR));
}

#[test]
fn submitted_claim_expires_after_its_lease() {
    let store = Store::memory().unwrap().shared();
    let normal = service(&store, DAY);
    let lapsing = service(&store, Duration::ZERO);
    normal.acquire(&issue(1), &agent("a1")).unwrap();
    // Submitting with a zero lease ends the lease now: it lapses at once.
    let submitted = lapsing.submit(&issue(1), &agent("a1"), PR).unwrap();
    assert_eq!(submitted.status, ClaimStatus::Submitted);

    assert!(normal.list(None).unwrap().is_empty());
    assert!(normal.held_by(&issue(1), &agent("a1")).unwrap().is_none());
    assert!(normal.renew(&issue(1), &agent("a1")).is_err());
    assert!(normal.submit(&issue(1), &agent("a1"), PR).is_err());
    // Before anything rewrites it, the lapsed row already lists as expired.
    let expired = normal.list_status(None, &ClaimStatus::Expired).unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].status, ClaimStatus::Expired);
    assert_eq!(expired[0].pr_url.as_deref(), Some(PR));
    assert!(normal
        .list_status(None, &ClaimStatus::Submitted)
        .unwrap()
        .is_empty());

    assert!(matches!(
        normal.acquire(&issue(1), &agent("a2")).unwrap(),
        ClaimOutcome::Acquired { .. }
    ));
    // Acquiring marked the stale row expired; it still lists once.
    let expired = normal.list_status(None, &ClaimStatus::Expired).unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].agent, agent("a1"));
}

#[test]
fn lapsed_submission_is_only_the_latest_claim_of_the_same_agent() {
    let store = Store::memory().unwrap().shared();
    let normal = service(&store, DAY);
    let lapsing = service(&store, Duration::ZERO);
    let a1 = agent("a1");
    assert!(normal.lapsed_submission(&issue(1), &a1).unwrap().is_none());

    // Live (active, then submitted): not lapsed.
    normal.acquire(&issue(1), &a1).unwrap();
    assert!(normal.lapsed_submission(&issue(1), &a1).unwrap().is_none());
    normal.submit(&issue(1), &a1, PR).unwrap();
    assert!(normal.lapsed_submission(&issue(1), &a1).unwrap().is_none());

    // Lapsed after `claim submit`: found, for that agent only, read-only.
    lapsing.submit(&issue(1), &a1, PR).unwrap();
    let lapsed = normal
        .lapsed_submission(&issue(1), &a1)
        .unwrap()
        .expect("lapsed submission");
    assert_eq!(lapsed.status, ClaimStatus::Expired);
    assert_eq!(lapsed.pr_url.as_deref(), Some(PR));
    assert!(normal
        .lapsed_submission(&issue(1), &agent("a2"))
        .unwrap()
        .is_none());
    assert!(normal.lapsed_submission(&issue(2), &a1).unwrap().is_none());

    // A later claim by another agent hides it, even once that one lapses.
    lapsing.acquire(&issue(1), &agent("a2")).unwrap();
    assert!(normal.lapsed_submission(&issue(1), &a1).unwrap().is_none());

    // A released submission is not a lapse.
    normal.acquire(&issue(3), &a1).unwrap();
    normal.submit(&issue(3), &a1, PR).unwrap();
    assert!(normal.release(&issue(3), &a1).unwrap());
    assert!(normal.lapsed_submission(&issue(3), &a1).unwrap().is_none());

    // A lapsed claim that never recorded a PR is not a submission.
    lapsing.acquire(&issue(4), &a1).unwrap();
    assert!(normal.lapsed_submission(&issue(4), &a1).unwrap().is_none());
}

/// Every stored claim, in every effective status (to see that nothing was written).
fn every_claim(claims: &ClaimService) -> Vec<contrib_scout_core::models::Claim> {
    [
        ClaimStatus::Active,
        ClaimStatus::Submitted,
        ClaimStatus::Released,
        ClaimStatus::Expired,
    ]
    .iter()
    .flat_map(|status| claims.list_status(None, status).unwrap())
    .collect()
}

/// `agent` submits `pr` on `issue` and lets the lease lapse; returns that claim
/// as `lapsed_submission` reads it.
fn lapse(store: &SharedStore, issue: &IssueRef, agent: &AgentId, pr: &str) -> Claim {
    let normal = service(store, DAY);
    let lapsing = service(store, Duration::ZERO);
    normal.acquire(issue, agent).unwrap();
    lapsing.submit(issue, agent, pr).unwrap();
    normal
        .lapsed_submission(issue, agent)
        .unwrap()
        .expect("lapsed submission")
}

#[test]
fn recover_restores_the_expected_lapsed_submission_in_one_write() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let a1 = agent("a1");
    let lapsed = lapse(&store, &issue(1), &a1, PR);

    let Recovery::Recovered { claim } = claims.recover(&issue(1), &a1, &lapsed).unwrap() else {
        panic!("expected a recovery")
    };
    assert_eq!(claim.status, ClaimStatus::Submitted);
    assert_eq!(claim.pr_url.as_deref(), Some(PR));
    assert!(claim.lease_until > Utc::now());
    assert_eq!(claims.list(None).unwrap(), [claim]);

    // A second attempt with the same (now superseded) identity writes nothing.
    let before = every_claim(&claims);
    assert!(matches!(
        claims.recover(&issue(1), &a1, &lapsed).unwrap(),
        Recovery::Held { .. }
    ));
    assert_eq!(every_claim(&claims), before);
}

#[test]
fn recover_refuses_when_another_claim_came_in_between() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let a1 = agent("a1");
    let a2 = agent("a2");
    let lapsed = lapse(&store, &issue(1), &a1, PR);

    // Another agent takes and releases the issue after the lapse was read.
    claims.acquire(&issue(1), &a2).unwrap();
    assert!(claims.release(&issue(1), &a2).unwrap());
    let before = every_claim(&claims);
    assert_eq!(
        claims.recover(&issue(1), &a1, &lapsed).unwrap(),
        Recovery::Superseded
    );
    assert_eq!(every_claim(&claims), before, "nothing written");

    // Another agent holds it now: reported as held, nothing written.
    let lapsed = lapse(&store, &issue(2), &a1, PR);
    claims.acquire(&issue(2), &a2).unwrap();
    let before = every_claim(&claims);
    let Recovery::Held { claim } = claims.recover(&issue(2), &a1, &lapsed).unwrap() else {
        panic!("expected held")
    };
    assert_eq!(claim.agent, a2);
    assert_eq!(every_claim(&claims), before);

    // An identity that does not match the latest row (another agent's, a
    // different PR, a still-live claim) is superseded too.
    let lapsed = lapse(&store, &issue(3), &a1, PR);
    for expected in [
        Claim {
            agent: a2.clone(),
            ..lapsed.clone()
        },
        Claim {
            pr_url: Some("https://github.com/a/b/pull/99".into()),
            ..lapsed.clone()
        },
        Claim {
            claimed_at: lapsed.claimed_at - chrono::TimeDelta::seconds(1),
            ..lapsed.clone()
        },
        Claim {
            pr_url: None,
            ..lapsed.clone()
        },
    ] {
        let before = every_claim(&claims);
        assert_eq!(
            claims.recover(&issue(3), &a1, &expected).unwrap(),
            Recovery::Superseded,
            "{expected:?}"
        );
        assert_eq!(every_claim(&claims), before);
    }
    // The caller must be the lapsed claim's agent.
    assert_eq!(
        claims.recover(&issue(3), &a2, &lapsed).unwrap(),
        Recovery::Superseded
    );
}

#[test]
fn recover_never_rewrites_a_live_claim_of_the_same_agent() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let a1 = agent("a1");
    let lapsed = lapse(&store, &issue(1), &a1, PR);

    // The same agent re-took the issue and submitted a newer PR meanwhile.
    claims.acquire(&issue(1), &a1).unwrap();
    let newer = claims
        .submit(&issue(1), &a1, "https://github.com/a/b/pull/3")
        .unwrap();
    let before = every_claim(&claims);
    let Recovery::Held { claim } = claims.recover(&issue(1), &a1, &lapsed).unwrap() else {
        panic!("expected held")
    };
    assert_eq!(claim, newer, "pr_url and lease unchanged");
    assert_eq!(every_claim(&claims), before);
}

#[test]
fn list_by_status() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    let lapsing = service(&store, Duration::ZERO);
    let (a1, a2) = (agent("a1"), agent("a2"));
    claims.acquire(&issue(1), &a1).unwrap(); // active
    claims.acquire(&issue(2), &a1).unwrap();
    claims.submit(&issue(2), &a1, PR).unwrap(); // submitted
    claims.acquire(&issue(3), &a2).unwrap();
    claims.release(&issue(3), &a2).unwrap(); // released
    lapsing.acquire(&issue(4), &a2).unwrap(); // lapsed -> expired
    claims.acquire(&issue(5), &a2).unwrap();
    claims.submit(&issue(5), &a2, PR).unwrap(); // submitted (a2)

    let numbers = |status: ClaimStatus, who: Option<&AgentId>| -> Vec<u64> {
        let list = claims.list_status(who, &status).unwrap();
        assert!(list.iter().all(|c| c.status == status), "{list:?}");
        let mut numbers: Vec<u64> = list.iter().map(|c| c.issue.number).collect();
        numbers.sort_unstable();
        numbers
    };
    assert_eq!(numbers(ClaimStatus::Active, None), [1]);
    assert_eq!(numbers(ClaimStatus::Submitted, None), [2, 5]);
    assert_eq!(numbers(ClaimStatus::Submitted, Some(&a2)), [5]);
    assert_eq!(numbers(ClaimStatus::Released, None), [3]);
    assert_eq!(numbers(ClaimStatus::Expired, None), [4]);
    assert_eq!(numbers(ClaimStatus::Expired, Some(&a1)), Vec::<u64>::new());
    // The default listing is every live claim: active and submitted.
    assert_eq!(claims.list(None).unwrap().len(), 3);
    // An unknown status lists nothing rather than failing.
    assert!(claims
        .list_status(None, &ClaimStatus::Unknown("held".into()))
        .unwrap()
        .is_empty());
}

#[test]
fn prune_keeps_live_submitted_claims() {
    let store = Store::memory().unwrap().shared();
    let claims = service(&store, DAY);
    claims.acquire(&issue(1), &agent("a1")).unwrap();
    claims.submit(&issue(1), &agent("a1"), PR).unwrap();
    claims.acquire(&issue(2), &agent("a1")).unwrap();
    claims.release(&issue(2), &agent("a1")).unwrap();
    let future = chrono::Utc::now() + chrono::TimeDelta::hours(1);
    let stats = store.lock().unwrap().prune(future).unwrap();
    assert_eq!(stats.deleted["claims"], 1, "only the released claim goes");
    assert_eq!(
        claims
            .held_by(&issue(1), &agent("a1"))
            .unwrap()
            .unwrap()
            .status,
        ClaimStatus::Submitted
    );
}

#[test]
fn expired_leases_are_released() {
    let store = Store::memory().unwrap().shared();
    let short = service(&store, Duration::ZERO);
    short.acquire(&issue(1), &agent("a1")).unwrap();
    assert!(short.list(None).unwrap().is_empty());
    assert!(short.held_by(&issue(1), &agent("a1")).unwrap().is_none());
    assert!(short.renew(&issue(1), &agent("a1")).is_err());

    let normal = service(&store, DAY);
    assert!(matches!(
        normal.acquire(&issue(1), &agent("a2")).unwrap(),
        ClaimOutcome::Acquired { .. }
    ));
}

#[test]
fn ended_claims_are_ordered_by_when_they_ended() {
    let mut store = Store::memory().unwrap();
    let t0 = chrono::Utc::now() - chrono::TimeDelta::hours(1);
    let at = |s: i64| t0 + chrono::TimeDelta::seconds(s);
    let a = agent("a1");

    // Released: by release time, whatever lease the claim had left.
    store
        .claim_issue(&issue(1), &a, at(0), at(1000), None)
        .unwrap();
    store
        .claim_issue(&issue(2), &a, at(0), at(100), None)
        .unwrap();
    assert!(store.release_claim(&issue(1), &a, at(10)).unwrap());
    assert!(store.release_claim(&issue(2), &a, at(20)).unwrap());

    // Expired: by lease end. #11 and #12 are rewritten to 'expired' by the
    // same later write (equal updated_at); #13 lapsed and was never rewritten.
    store
        .claim_issue(&issue(11), &a, at(0), at(50), None)
        .unwrap();
    store
        .claim_issue(&issue(12), &a, at(0), at(30), None)
        .unwrap();
    assert_eq!(store.expire_claims(at(200)).unwrap(), 2);
    store
        .claim_issue(&issue(13), &a, at(60), at(70), None)
        .unwrap();

    let now = at(300);
    let numbers = |status: ClaimStatus| -> Vec<u64> {
        store
            .claims_by_status(None, &status, now)
            .unwrap()
            .iter()
            .map(|c| c.issue.number)
            .collect()
    };
    assert_eq!(numbers(ClaimStatus::Released), [2, 1]);
    assert_eq!(numbers(ClaimStatus::Expired), [13, 11, 12]);
}

#[test]
fn claim_history_lists_the_newest_claims_oldest_first_with_release_times() {
    let mut store = Store::memory().unwrap();
    let t0 = chrono::Utc::now() - chrono::TimeDelta::hours(1);
    let at = |s: i64| t0 + chrono::TimeDelta::seconds(s);
    let now = at(300);
    assert!(store.claim_history(&issue(1), now, 10).unwrap().is_empty());

    // a1 records a branch and a PR, then releases.
    store
        .claim_issue(&issue(1), &agent("a1"), at(0), at(1000), Some("fix-1"))
        .unwrap();
    store
        .submit_claim(&issue(1), &agent("a1"), at(5), at(1000), PR)
        .unwrap()
        .unwrap();
    assert!(store
        .release_claim(&issue(1), &agent("a1"), at(10))
        .unwrap());
    // a2 takes a short claim that lapses.
    store
        .claim_issue(&issue(1), &agent("a2"), at(20), at(30), None)
        .unwrap();
    // a3 holds it now; another issue is not listed.
    store
        .claim_issue(&issue(1), &agent("a3"), at(40), at(4000), None)
        .unwrap();
    store
        .claim_issue(&issue(2), &agent("a1"), at(40), at(4000), None)
        .unwrap();

    let history = store.claim_history(&issue(1), now, 10).unwrap();
    let summary: Vec<_> = history
        .iter()
        .map(|r| (r.claim.agent.as_str(), r.claim.status.clone()))
        .collect();
    assert_eq!(
        summary,
        [
            ("a1", ClaimStatus::Released),
            ("a2", ClaimStatus::Expired),
            ("a3", ClaimStatus::Active),
        ]
    );
    let first = &history[0];
    assert_eq!(first.claim.branch.as_deref(), Some("fix-1"));
    assert_eq!(first.claim.pr_url.as_deref(), Some(PR));
    assert_eq!(first.claim.claimed_at.timestamp(), at(0).timestamp());
    assert_eq!(first.released_at.unwrap().timestamp(), at(10).timestamp());
    // Only a release records when the claim ended.
    assert!(history[1].released_at.is_none());
    assert!(history[2].released_at.is_none());

    // The limit keeps the newest claims, still oldest first.
    let newest = store.claim_history(&issue(1), now, 2).unwrap();
    assert_eq!(newest, history[1..]);
}

#[test]
fn claim_history_reports_a_lapsed_lease_as_expired_before_any_sweep() {
    let mut store = Store::memory().unwrap();
    let t0 = chrono::Utc::now() - chrono::TimeDelta::hours(1);
    let at = |s: i64| t0 + chrono::TimeDelta::seconds(s);
    store
        .claim_issue(&issue(1), &agent("a1"), at(0), at(30), Some("fix-1"))
        .unwrap();

    // Nothing has swept the claim: it is still stored as active.
    let before = store.claim_history(&issue(1), at(10), 10).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].claim.status, ClaimStatus::Active);

    // Past the lease, with no sweep in between, it reads as expired.
    let after = store.claim_history(&issue(1), at(60), 10).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].claim.status, ClaimStatus::Expired);
    assert!(after[0].released_at.is_none());
}

#[test]
fn gate_log_tolerates_a_non_text_error_in_a_snapshot() {
    let path = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!(
            "gate-log-odd-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ))
        .join("scout.db");
    let store = Store::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    // Valid for SQLite's json_valid (depth limit 1000) but beyond serde_json's
    // 128-level recursion limit.
    let deep = format!(
        r#"{{"error":"deep","x":{}{}}}"#,
        "[".repeat(200),
        "]".repeat(200)
    );
    for (snapshot, kind) in [
        (r#"{"error":7}"#, "start"),
        (r#"{"error":{"code":"x"}}"#, "pr"),
        (r#"{"error":null}"#, "start"),
        ("not json", "start"),
        (deep.as_str(), "pr"),
    ] {
        conn.execute(
            "INSERT INTO gate_log (kind, issue_ref, agent_id, verdict, reasons_json, snapshot_json, as_of)
             VALUES (?1, 'o/r#1', 'a1', 'error', '[]', ?2, 0)",
            rusqlite::params![kind, snapshot],
        )
        .unwrap();
    }
    drop(conn);
    for full in [false, true] {
        let entries = store.gate_log(None, 20, full).unwrap();
        let errors: Vec<Option<&str>> = entries.iter().map(|e| e.error.as_deref()).collect();
        assert_eq!(
            errors,
            [Some("deep"), None, None, Some(r#"{"code":"x"}"#), Some("7")],
            "full={full}"
        );
        // Corrupt or unreadable snapshots list without a report; the others carry theirs.
        let reports: Vec<bool> = entries.iter().map(|e| e.report.is_some()).collect();
        assert_eq!(reports, [false, false, full, full, full], "full={full}");
    }
}
