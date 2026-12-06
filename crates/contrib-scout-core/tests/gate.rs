//! Live gates over FixtureTransport (§8, §13): pass path, every block reason,
//! fail closed on network errors, 304 as live confirmation, claims, gate_log.

use chrono::{TimeDelta, Utc};
use contrib_scout_core::config::Config;
use contrib_scout_core::coordinator::SqliteCoordinator;
use contrib_scout_core::gate::{
    looks_like_claim, pull_api_path, Gatekeeper, LiveGatekeeper, PrOptions,
};
use contrib_scout_core::gateway::{Budget, Gateway, HostPolicy};
use contrib_scout_core::issue_marks::{mark_issue, IssueVerdict, NewIssueMark, SkipReason};
use contrib_scout_core::models::{
    BlockReason, ClaimStatus, Evidence, GateKind, GateReport, GateVerdict, ObservationKind,
    ObservationSeverity, PolicyMark, PolicyScope, Requirement, Restriction, Stance,
};
use contrib_scout_core::policy::CANDIDATE_PATHS;
use contrib_scout_core::store::{SharedStore, Store};
use contrib_scout_core::transport::fixture::Recorded;
use contrib_scout_core::transport::{ApiResponse, FixtureTransport};
use contrib_scout_core::{AgentId, IssueRef, MarkTarget, RepoName, ScoutError};
use serde_json::{json, Map, Value};
use std::sync::{Arc, PoisonError};

const ISSUE: &str = "/repos/o/r/issues/7";
const COMMENTS: &str = "/repos/o/r/issues/7/comments?per_page=20&page=1";
const TIMELINE: &str = "/repos/o/r/issues/7/timeline?per_page=100";
const ORG_HEAD: &str = "/repos/o/.github/commits/HEAD";
const REPO_HEAD: &str = "/repos/o/r/commits/HEAD";
const SHA: &str = "4444444444444444444444444444444444444444";
const CONTRIBUTING: &str = "# Contributing\nAI-assisted PRs must say so in the description.\n";
const TEMPLATE: &str = "## Summary\n\n- [ ] I disclosed any AI assistance\n";

struct Harness {
    fixture: Arc<FixtureTransport>,
    gateway: Arc<Gateway>,
    store: SharedStore,
    gate: LiveGatekeeper,
}

fn harness() -> Harness {
    let store = Store::memory().unwrap().shared();
    let fixture = Arc::new(FixtureTransport::new());
    let policy = HostPolicy {
        max_attempts: 1,
        ..HostPolicy::default()
    };
    let gateway = Arc::new(
        Gateway::new(fixture.clone(), policy, Budget::new(200))
            .with_cache(store.clone())
            .with_sleep(Arc::new(|_| {})),
    );
    let config = Config::default();
    let coordinator = Arc::new(SqliteCoordinator::from_config(
        store.clone(),
        agent("a1"),
        &config,
    ));
    let gate = LiveGatekeeper::new(gateway.clone(), store.clone(), config, coordinator);
    Harness {
        fixture,
        gateway,
        store,
        gate,
    }
}

fn agent(id: &str) -> AgentId {
    id.parse().unwrap()
}

fn repo() -> RepoName {
    "o/r".parse().unwrap()
}

fn issue_ref() -> IssueRef {
    IssueRef::new(repo(), 7)
}

fn store(h: &Harness) -> std::sync::MutexGuard<'_, Store> {
    h.store.lock().unwrap_or_else(PoisonError::into_inner)
}

fn put_mark(h: &Harness, edit: impl FnOnce(&mut PolicyMark)) {
    let now = Utc::now();
    let mut mark = PolicyMark {
        target: MarkTarget::Repo(repo()),
        stance: Stance::Disclose,
        scope: PolicyScope::default(),
        requirements: vec![Requirement::DiscloseInPr, Requirement::AssistedByTrailer],
        evidence: vec![Evidence {
            path: "CONTRIBUTING.md".into(),
            lines: None,
            url: format!("https://github.com/o/r/blob/{SHA}/CONTRIBUTING.md#L2"),
            excerpt: "AI-assisted PRs must say so".into(),
        }],
        note: "AI allowed if disclosed".into(),
        marked_by: agent("a1"),
        marked_at: now,
        expires_at: now + TimeDelta::days(30),
    };
    edit(&mut mark);
    store(h).put_mark(&mark).unwrap();
}

/// What GitHub says in one gate run.
#[derive(Clone)]
struct Spec {
    viewer: &'static str,
    archived: bool,
    state: &'static str,
    labels: Vec<&'static str>,
    assignees: Vec<&'static str>,
    comments: Vec<Value>,
    timeline: Vec<Value>,
    /// `closedByPullRequestsReferences.nodes` of the issue.
    closing: Vec<Value>,
    files: bool,
    pulls: Vec<(u64, Value)>,
    /// `full_name` of the repository answer, when set.
    full_name: Option<&'static str>,
    /// `repository_url` of the issue answer, when set.
    repository_url: Option<&'static str>,
    /// `html_url` of the issue answer, when set.
    html_url: Option<&'static str>,
    /// `pageInfo.hasNextPage` of the closing references.
    closing_has_next: bool,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            viewer: "me",
            archived: false,
            state: "open",
            labels: vec!["bug"],
            assignees: Vec::new(),
            comments: Vec::new(),
            timeline: Vec::new(),
            closing: Vec::new(),
            files: false,
            pulls: Vec::new(),
            full_name: Some("o/r"),
            repository_url: None,
            html_url: Some("https://github.com/o/r/issues/7"),
            closing_has_next: false,
        }
    }
}

fn comment(id: u32, login: &str, association: &str, body: &str) -> Value {
    json!({
        "user": {"login": login},
        "author_association": association,
        "body": body,
        "created_at": "2026-11-20T00:00:00Z",
        "html_url": format!("https://github.com/o/r/issues/7#issuecomment-{id}"),
    })
}

fn linked_pr(number: u64, author: &str, state: &str) -> Value {
    json!({
        "event": "cross-referenced",
        "source": {"issue": {
            "number": number,
            "state": state,
            "user": {"login": author},
            "html_url": format!("https://github.com/o/r/pull/{number}"),
            "pull_request": {
                "html_url": format!("https://github.com/o/r/pull/{number}"),
                "merged_at": Value::Null,
            },
        }},
    })
}

/// A GraphQL answer listing `nodes` as the issue's closing references.
fn closing_answer(nodes: &[Value]) -> ApiResponse {
    closing_page(nodes, false)
}

/// [`closing_answer`] with `pageInfo.hasNextPage` set to `has_next`.
fn closing_page(nodes: &[Value], has_next: bool) -> ApiResponse {
    let end_cursor = if has_next {
        json!("Y3Vyc29y")
    } else {
        Value::Null
    };
    ApiResponse::json(
        200,
        &json!({"data": {"repository": {"issue": {"closedByPullRequestsReferences": {
            "nodes": nodes,
            "pageInfo": {"hasNextPage": has_next, "endCursor": end_cursor},
        }}}}}),
    )
}

/// A closing-reference node, shaped like GitHub's real answer (recorded
/// from cli/cli#15092, whose sidebar-linked PR #15127 has no timeline event).
fn closing_pr(number: u64, author: &str, state: &str, head: &str) -> Value {
    json!({
        "number": number,
        "url": format!("https://github.com/o/r/pull/{number}"),
        "state": state,
        "author": {"login": author},
        "headRefName": head,
        "merged": state == "MERGED",
    })
}

/// A real-shape `connected` timeline event (recorded from cli/cli#15019):
/// only a bare `subject`, no `pull_request` key, `html_url`, or `user`.
fn connected_pr(number: u64, state: &str) -> Value {
    json!({
        "event": "connected",
        "actor": {"login": "Copilot", "type": "Bot"},
        "commit_id": null,
        "created_at": "2026-11-16T14:11:14Z",
        "subject": {
            "draft": false,
            "merged_at": if state == "merged" { json!("2026-11-18T17:25:29Z") } else { Value::Null },
            "number": number,
            "repository": {"full_name": "o/r", "html_url": "https://github.com/o/r"},
            "state": state,
            "title": "Fix the widget",
            "type": "pull_request",
            "url": format!("https://api.github.com/repos/o/r/pulls/{number}"),
        },
    })
}

fn pull(number: u64, author: &str, head: &str) -> (u64, Value) {
    (
        number,
        json!({"number": number, "user": {"login": author}, "head": {"ref": head}}),
    )
}

fn issue_json(spec: &Spec) -> Value {
    let mut body = json!({
        "number": 7,
        "title": "Widget crashes",
        "state": spec.state,
        "labels": spec.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
        "assignees": spec.assignees.iter().map(|a| json!({"login": a})).collect::<Vec<_>>(),
        "comments": spec.comments.len(),
        "created_at": "2026-11-01T00:00:00Z",
        "updated_at": "2026-11-20T00:00:00Z",
        "user": {"login": "reporter"},
        "body": "Steps to reproduce: run it.",
    });
    if let Some(url) = spec.html_url {
        body["html_url"] = json!(url);
    }
    if let Some(url) = spec.repository_url {
        body["repository_url"] = json!(url);
    }
    body
}

/// The repository answer; `full_name` is left out when unset.
fn repo_json(spec: &Spec) -> Value {
    let mut body = json!({"archived": spec.archived, "fork": false, "default_branch": "main"});
    if let Some(name) = spec.full_name {
        body["full_name"] = json!(name);
    }
    body
}

fn listing() -> Value {
    let entry = |name: &str, oid: &str, size: usize| json!({"name": name, "type": "blob", "oid": oid, "object": {"byteSize": size}});
    let blob = |oid: &str, text: &str| json!({"oid": oid, "byteSize": text.len(), "isTruncated": false, "text": text});
    let mut repo = Map::new();
    repo.insert(
        "d0".into(),
        json!({"entries": [entry("CONTRIBUTING.md", "c1", CONTRIBUTING.len())]}),
    );
    repo.insert(
        "d1".into(),
        json!({"entries": [entry("PULL_REQUEST_TEMPLATE.md", "t1", TEMPLATE.len())]}),
    );
    repo.insert("d2".into(), Value::Null);
    for (j, path) in CANDIDATE_PATHS.iter().enumerate() {
        let text = match *path {
            "CONTRIBUTING.md" => blob("c1", CONTRIBUTING),
            ".github/PULL_REQUEST_TEMPLATE.md" => blob("t1", TEMPLATE),
            _ => Value::Null,
        };
        repo.insert(format!("f{j}"), text);
    }
    json!({"data": {"s0": Value::Object(repo)}})
}

fn not_found() -> ApiResponse {
    ApiResponse::json(404, &json!({"message": "Not Found"}))
}

/// Scripts one gate run in request order.
fn script(fixture: &FixtureTransport, spec: &Spec) {
    fixture.expect_get(
        "/user",
        ApiResponse::json(200, &json!({"login": spec.viewer})),
    );
    fixture.expect_get(
        "/repos/o/r",
        ApiResponse::json(200, &repo_json(spec)).with_etag("\"repo\""),
    );
    fixture.expect_get(
        ISSUE,
        ApiResponse::json(200, &issue_json(spec)).with_etag("\"issue\""),
    );
    if !spec.comments.is_empty() {
        fixture.expect_get(
            COMMENTS,
            ApiResponse::json(200, &Value::Array(spec.comments.clone())).with_etag("\"comments\""),
        );
    }
    fixture.expect_get(
        TIMELINE,
        ApiResponse::json(200, &Value::Array(spec.timeline.clone())).with_etag("\"timeline\""),
    );
    fixture.expect_graphql(closing_page(&spec.closing, spec.closing_has_next));
    fixture.expect_get(ORG_HEAD, not_found());
    if spec.files {
        fixture.expect_get(REPO_HEAD, ApiResponse::new(200, SHA).with_etag("\"head\""));
        fixture.expect_graphql(ApiResponse::json(200, &listing()));
    } else {
        fixture.expect_get(REPO_HEAD, not_found());
    }
    for (number, body) in &spec.pulls {
        fixture.expect_get(
            format!("/repos/o/r/pulls/{number}"),
            ApiResponse::json(200, body),
        );
    }
}

fn start(h: &Harness, spec: &Spec, who: &str) -> GateReport {
    script(&h.fixture, spec);
    let report = h.gate.start(&issue_ref(), &agent(who)).unwrap();
    h.fixture.assert_drained();
    report
}

fn pr(h: &Harness, spec: &Spec, who: &str, options: &PrOptions) -> GateReport {
    script(&h.fixture, spec);
    let report = h.gate.pr(&issue_ref(), &agent(who), options).unwrap();
    h.fixture.assert_drained();
    report
}

/// `gate start` that local state blocks before any request: nothing is scripted.
fn start_local(h: &Harness, who: &str) -> GateReport {
    let report = h.gate.start(&issue_ref(), &agent(who)).unwrap();
    h.fixture.assert_drained();
    report
}

/// `gate pr` that local state blocks before any request: nothing is scripted.
fn pr_local(h: &Harness, who: &str, options: &PrOptions) -> GateReport {
    let report = h.gate.pr(&issue_ref(), &agent(who), options).unwrap();
    h.fixture.assert_drained();
    report
}

fn reasons(report: &GateReport) -> Vec<BlockReason> {
    report.blocked_by.iter().map(|f| f.reason.clone()).collect()
}

fn kinds(report: &GateReport) -> Vec<ObservationKind> {
    report.observations.iter().map(|o| o.kind.clone()).collect()
}

fn branch(name: &str) -> PrOptions {
    PrOptions {
        branch: Some(name.into()),
        approval_url: None,
    }
}

#[test]
fn start_passes_acquires_a_claim_and_logs() {
    let h = harness();
    put_mark(&h, |_| {});
    let report = start(&h, &Spec::default(), "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(report.kind, GateKind::Start);
    assert_eq!(report.viewer.as_deref(), Some("me"));
    let claim = report.claim.as_ref().expect("claim acquired");
    assert_eq!(claim.agent, agent("a1"));
    assert_eq!(claim.status, ClaimStatus::Active);
    // Requirements preview; the checklist is a `gate pr` thing.
    assert_eq!(
        report.requirements,
        [Requirement::DiscloseInPr, Requirement::AssistedByTrailer]
    );
    assert!(report.checklist.is_empty());
    let raw = &report.raw;
    assert_eq!(
        raw.issue.as_ref().unwrap().body.as_deref(),
        Some("Steps to reproduce: run it.")
    );
    assert_eq!(
        raw.policy_mark.as_ref().unwrap().note,
        "AI allowed if disclosed"
    );
    // user, repo, issue, timeline, closing references (GraphQL), two policy
    // HEADs: a bounded number of live reads.
    assert_eq!(h.fixture.request_count(), 7);
    assert_eq!(h.gateway.metrics().requests, 7);

    let log = store(&h).gate_reports(Some(&issue_ref())).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].verdict, GateVerdict::Pass);
    assert_eq!(log[0].claim, report.claim);
}

#[test]
fn second_agent_is_blocked_and_pr_needs_the_claim() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);

    let other = start_local(&h, "a2");
    assert_eq!(reasons(&other), [BlockReason::ClaimedByOther]);
    assert!(other.claim.is_none());

    let other_pr = pr_local(&h, "a2", &PrOptions::default());
    assert_eq!(reasons(&other_pr), [BlockReason::ClaimedByOther]);

    h.gate.claims().release(&issue_ref(), &agent("a1")).unwrap();
    let nobody = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(reasons(&nobody), [BlockReason::ClaimNotHeld]);
}

/// Another agent's live local claim is known before any network call: both
/// gates block with `claimed_by_other` without a request, and still log it.
#[test]
fn another_agents_live_claim_blocks_before_any_request_and_is_logged() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let requests = h.fixture.request_count();
    let metered = h.gateway.metrics().requests;

    // Nothing is scripted: any request would fail the gate.
    let other = h.gate.start(&issue_ref(), &agent("a2")).unwrap();
    let other_pr = h
        .gate
        .pr(&issue_ref(), &agent("a2"), &branch("fix-7"))
        .unwrap();
    h.fixture.assert_drained();
    assert_eq!(h.fixture.request_count(), requests);
    assert_eq!(h.gateway.metrics().requests, metered);

    for (report, kind) in [(&other, GateKind::Start), (&other_pr, GateKind::Pr)] {
        assert_eq!(report.kind, kind);
        assert_eq!(report.agent, agent("a2"));
        assert_eq!(report.verdict, GateVerdict::Blocked);
        assert_eq!(reasons(report), [BlockReason::ClaimedByOther]);
        assert!(
            report.blocked_by[0]
                .detail
                .starts_with("claimed locally by a1 until "),
            "{:?}",
            report.blocked_by
        );
        assert!(report.claim.is_none());
        // No live data was read.
        assert!(report.viewer.is_none());
        assert!(report.raw.issue.is_none());
        assert!(report.raw.repo.is_none());
        assert!(report.raw.policy_files.is_empty());
        assert!(report.checklist.is_empty());
        assert!(report.after_pr.is_empty());
        assert!(report.error.is_none());
        // Local data is still reported.
        assert_eq!(
            report.raw.policy_mark.as_ref().unwrap().note,
            "AI allowed if disclosed"
        );
        assert_eq!(
            report.requirements,
            [Requirement::DiscloseInPr, Requirement::AssistedByTrailer]
        );
    }

    let log = store(&h).gate_log(Some(&issue_ref()), 20, true).unwrap();
    let summary: Vec<_> = log
        .iter()
        .map(|e| (e.kind.as_str(), e.agent.as_str(), e.verdict.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            ("pr", "a2", "blocked"),
            ("start", "a2", "blocked"),
            ("start", "a1", "pass"),
        ]
    );
    for entry in &log[..2] {
        assert_eq!(entry.reasons[0].reason, BlockReason::ClaimedByOther);
        assert!(entry.report.is_some());
    }

    // a1's claim is untouched and nothing was taken.
    let live = h.gate.claims().list(None).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].agent, agent("a1"));
}

/// A `bans` mark (the repository's, else its org's) is known before any
/// network call: both gates block with `policy_bans` without a request, and log it.
#[test]
fn a_bans_mark_blocks_before_any_request_and_is_logged() {
    let org = MarkTarget::Org("o".parse().unwrap());
    for target in [MarkTarget::Repo(repo()), org] {
        let h = harness();
        put_mark(&h, |m| {
            m.target = target.clone();
            m.stance = Stance::Bans;
            m.note = "No AI contributions".into();
        });
        let start_report = h.gate.start(&issue_ref(), &agent("a1")).unwrap();
        let pr_report = h
            .gate
            .pr(&issue_ref(), &agent("a1"), &PrOptions::default())
            .unwrap();
        h.fixture.assert_drained();
        assert_eq!(h.fixture.request_count(), 0, "{target}");
        assert_eq!(h.gateway.metrics().requests, 0, "{target}");

        for report in [&start_report, &pr_report] {
            assert_eq!(report.verdict, GateVerdict::Blocked, "{target}");
            assert_eq!(reasons(report), [BlockReason::PolicyBans], "{target}");
            assert_eq!(
                report.blocked_by[0].detail,
                format!("{target} is marked bans: \"No AI contributions\"")
            );
            assert!(report.claim.is_none());
            assert!(report.viewer.is_none());
            assert!(report.raw.issue.is_none());
            assert!(report.raw.repo.is_none());
            assert!(report.checklist.is_empty());
            assert_eq!(report.raw.policy_mark.as_ref().unwrap().target, target);
        }
        assert!(h.gate.claims().list(None).unwrap().is_empty());
        let logged = store(&h).gate_reports(None).unwrap();
        assert_eq!(logged, [start_report, pr_report], "{target}");
    }
}

/// Both local blocks at once are reported together, in `evaluate`'s order.
#[test]
fn a_bans_mark_and_another_agents_claim_both_block_before_any_request() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    put_mark(&h, |m| m.stance = Stance::Bans);
    let requests = h.fixture.request_count();
    let report = h.gate.start(&issue_ref(), &agent("a2")).unwrap();
    assert_eq!(h.fixture.request_count(), requests);
    assert_eq!(
        reasons(&report),
        [BlockReason::PolicyBans, BlockReason::ClaimedByOther]
    );
}

/// A report blocked before any request still carries the issue's mark and the
/// `--approval-url` given, exactly as the live path reports them.
#[test]
fn local_block_reports_the_issue_mark_and_approval_url_like_a_live_run() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let new = NewIssueMark {
        issue: issue_ref(),
        verdict: IssueVerdict::Shortlist,
        reason: None,
        note: "Small, well scoped".into(),
        expires_at: None,
    };
    mark_issue(&mut store(&h), new, &agent("a3"), Utc::now()).unwrap();
    let options = PrOptions {
        branch: None,
        approval_url: Some("https://github.com/o/r/issues/7#issuecomment-4".into()),
    };

    // a2 is blocked by a1's claim before any request.
    let blocked = pr_local(&h, "a2", &options);
    assert_eq!(reasons(&blocked), [BlockReason::ClaimedByOther]);
    let mark = blocked
        .raw
        .issue_mark
        .as_ref()
        .expect("issue mark reported");
    assert_eq!(mark.verdict, IssueVerdict::Shortlist);
    assert_eq!(mark.note, "Small, well scoped");
    assert_eq!(mark.marked_by, agent("a3"));
    assert_eq!(blocked.approval_url, options.approval_url);

    // The holder's live run reports the same mark and approval URL.
    let live = pr(&h, &Spec::default(), "a1", &options);
    assert_eq!(live.verdict, GateVerdict::Pass, "{:?}", live.blocked_by);
    assert_eq!(blocked.raw.issue_mark, live.raw.issue_mark);
    assert_eq!(blocked.approval_url, live.approval_url);
}

#[test]
fn blocked_start_does_not_acquire_a_claim() {
    let h = harness();
    let report = start(&h, &Spec::default(), "a1");
    assert_eq!(report.verdict, GateVerdict::Blocked);
    assert_eq!(reasons(&report), [BlockReason::PolicyUnmarked]);
    assert!(report.claim.is_none());
    assert!(h.gate.claims().list(None).unwrap().is_empty());
}

#[test]
fn each_block_reason() {
    type Setup = fn(&Harness, &mut Spec);
    let cases: Vec<(BlockReason, Setup)> = vec![
        (BlockReason::IssueClosed, |_, s| s.state = "closed"),
        (BlockReason::AssignedToOther, |_, s| {
            s.assignees = vec!["someone"]
        }),
        (BlockReason::PrExists, |_, s| {
            s.timeline = vec![linked_pr(8, "someone", "open")]
        }),
        (BlockReason::RepoArchived, |_, s| s.archived = true),
        // `policy_bans` blocks before any request; see
        // `a_bans_mark_blocks_before_any_request_and_is_logged`.
        (BlockReason::ForbiddenLabel, |h, s| {
            s.labels = vec!["Good First Issue"];
            put_mark(h, |m| {
                m.scope.forbidden_labels = vec!["good first issue".into()]
            });
        }),
        (BlockReason::IssueSkipped, |h, _| {
            let new = NewIssueMark {
                issue: issue_ref(),
                verdict: IssueVerdict::Skip,
                reason: Some(SkipReason::TooLarge),
                note: "Needs a redesign".into(),
                expires_at: None,
            };
            mark_issue(&mut store(h), new, &agent("a3"), Utc::now()).unwrap();
        }),
    ];
    for (expected, setup) in cases {
        let h = harness();
        put_mark(&h, |_| {});
        let mut spec = Spec::default();
        setup(&h, &mut spec);
        let report = start(&h, &spec, "a1");
        assert_eq!(
            reasons(&report),
            std::slice::from_ref(&expected),
            "{expected}"
        );
        assert_eq!(report.verdict, GateVerdict::Blocked);
        assert!(report.claim.is_none(), "{expected}");
        let logged = store(&h).gate_reports(None).unwrap();
        assert_eq!(logged.last().unwrap().blocked_by, report.blocked_by);
    }
}

#[test]
fn forbidden_label_matches_normalised_spellings() {
    for (label, forbidden) in [
        ("good-first-issue", "Good First Issue"),
        ("Good_First  Issue ", "good first issue"),
        ("ÄRGER-Label", "ärger label"),
    ] {
        let h = harness();
        put_mark(&h, |m| m.scope.forbidden_labels = vec![forbidden.into()]);
        let spec = Spec {
            labels: vec![label],
            ..Spec::default()
        };
        let report = start(&h, &spec, "a1");
        assert_eq!(reasons(&report), [BlockReason::ForbiddenLabel], "{label:?}");
    }
}

#[test]
fn skip_blocks_pr_too_and_shortlist_only_observes() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let mut new = NewIssueMark {
        issue: issue_ref(),
        verdict: IssueVerdict::Skip,
        reason: Some(SkipReason::Duplicate),
        note: "Same as #3".into(),
        expires_at: None,
    };
    mark_issue(&mut store(&h), new.clone(), &agent("a2"), Utc::now()).unwrap();
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(reasons(&report), [BlockReason::IssueSkipped]);
    assert!(report.blocked_by[0].detail.contains("Same as #3"));

    new.verdict = IssueVerdict::Shortlist;
    new.reason = None;
    mark_issue(&mut store(&h), new, &agent("a2"), Utc::now()).unwrap();
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert!(kinds(&report).contains(&ObservationKind::IssueMark));
}

#[test]
fn assignment_to_the_viewer_and_comment_claims_are_reported_not_blocking() {
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        assignees: vec!["Me"],
        comments: vec![
            comment(
                1,
                "bob",
                "NONE",
                "I'd like to work on this, can you assign me?",
            ),
            comment(2, "carol", "NONE", "Same problem here."),
        ],
        timeline: vec![linked_pr(5, "dave", "closed")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(
        kinds(&report),
        [
            ObservationKind::AssignedToYou,
            ObservationKind::ClosedPr,
            ObservationKind::CommentClaim
        ]
    );
    let claim = &report.observations[2];
    assert_eq!(claim.severity.as_str(), "info");
    assert_eq!(
        claim.url.as_deref(),
        Some("https://github.com/o/r/issues/7#issuecomment-1")
    );
    assert_eq!(report.raw.issue.as_ref().unwrap().comments.len(), 2);
}

/// A gate report carries each comment body cut to 4000 characters, flagged
/// with `body_truncated` and the whole length in `body_chars`; the claim
/// heuristic still reads the whole body. Short comments are unchanged.
#[test]
fn long_comment_bodies_are_cut_in_the_report_after_every_check() {
    use contrib_scout_core::models::MAX_GATE_COMMENT_CHARS;
    assert_eq!(MAX_GATE_COMMENT_CHARS, 4000);
    let h = harness();
    put_mark(&h, |_| {});
    // A 55 KB bot comment, with a claim phrase only past the cut.
    let long = format!(
        "{} I'd like to work on this, please assign me.",
        "x".repeat(55_000)
    );
    let spec = Spec {
        comments: vec![
            comment(1, "bot", "NONE", &long),
            comment(2, "carol", "NONE", "Same problem here."),
        ],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(kinds(&report), [ObservationKind::CommentClaim]);
    assert_eq!(
        report.observations[0].url.as_deref(),
        Some("https://github.com/o/r/issues/7#issuecomment-1")
    );

    let comments = &report.raw.issue.as_ref().unwrap().comments;
    let cut = &comments[0];
    assert_eq!(cut.body, "x".repeat(4000));
    assert!(cut.body_truncated);
    assert_eq!(cut.body_chars, Some(long.chars().count() as u64));
    let short = &comments[1];
    assert_eq!(short.body, "Same problem here.");
    assert!(!short.body_truncated);
    assert_eq!(short.body_chars, None);

    let json = serde_json::to_value(&report).unwrap();
    let text = json.to_string();
    assert!(text.len() < 10_000, "{} bytes", text.len());
    let raw = &json["raw"]["issue"]["comments"];
    assert_eq!(raw[0]["body_truncated"], true);
    assert_eq!(raw[0]["body_chars"], 55_000 + 44);
    // Omitted when nothing was cut, as `issue show` writes comments.
    assert!(raw[1].get("body_truncated").is_none(), "{}", raw[1]);
    assert!(raw[1].get("body_chars").is_none(), "{}", raw[1]);

    // `issue show` reads the same comments (here from the cache this gate
    // filled) verbatim: nothing is cut there.
    use contrib_scout_core::index::GitHubIndexer;
    let shown = GitHubIndexer::new(h.gateway.clone(), h.store.clone(), Config::default())
        .fetch_issue(&issue_ref(), contrib_scout_core::Freshness::Offline)
        .unwrap();
    assert_eq!(shown.detail.comments[0].body, long);
    assert!(!shown.detail.comments[0].body_truncated);

    // The cut counts characters, not bytes, and never splits one.
    let mut wide = cut.clone();
    wide.body = "é".repeat(4001);
    wide.truncate_body();
    assert_eq!(wide.body, "é".repeat(4000));
    assert_eq!(wide.body_chars, Some(4001));
    let mut exact = cut.clone();
    exact.body = "é".repeat(4000);
    exact.body_truncated = false;
    exact.body_chars = None;
    exact.truncate_body();
    assert_eq!(exact.body, "é".repeat(4000));
    assert!(!exact.body_truncated);
}

#[test]
fn pr_returns_full_policy_text_requirements_and_excludes_own_branch() {
    let h = harness();
    put_mark(&h, |m| {
        m.requirements.push(Requirement::LabelPr("ai".into()))
    });
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);

    let spec = Spec {
        files: true,
        timeline: vec![linked_pr(8, "me", "open")],
        pulls: vec![pull(8, "me", "fix-7")],
        ..Spec::default()
    };
    let report = pr(&h, &spec, "a1", &branch("fix-7"));
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert!(kinds(&report).contains(&ObservationKind::OwnPrExcluded));
    let linked = &report.raw.issue.as_ref().unwrap().linked_prs[0];
    assert_eq!(linked.head_ref.as_deref(), Some("fix-7"));

    // Full current text of every candidate file.
    let texts: Vec<(&str, Option<&str>)> = report
        .raw
        .policy_files
        .iter()
        .map(|f| (f.path.as_str(), f.text.as_deref()))
        .collect();
    assert_eq!(
        texts,
        [
            ("CONTRIBUTING.md", Some(CONTRIBUTING)),
            (".github/PULL_REQUEST_TEMPLATE.md", Some(TEMPLATE)),
        ]
    );
    assert_eq!(
        report.requirements,
        [
            Requirement::DiscloseInPr,
            Requirement::AssistedByTrailer,
            Requirement::LabelPr("ai".into())
        ]
    );
    assert!(report.checklist.iter().any(|l| l.contains("Assisted-by:")));
    assert!(report
        .checklist
        .iter()
        .any(|l| l.starts_with("Follow the PR template o/r/.github/PULL_REQUEST_TEMPLATE.md")));
    assert_eq!(
        report.claim.as_ref().unwrap().branch.as_deref(),
        Some("fix-7")
    );
    let pulls: Vec<_> = h
        .fixture
        .requests()
        .iter()
        .filter_map(Recorded::path)
        .filter(|p| p.contains("/pulls/"))
        .map(str::to_owned)
        .collect();
    assert_eq!(pulls, ["/repos/o/r/pulls/8"]);
}

#[test]
fn pr_with_another_branch_still_sees_the_pr() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let spec = Spec {
        timeline: vec![linked_pr(8, "me", "open"), linked_pr(9, "someone", "open")],
        pulls: vec![pull(8, "me", "other-work")],
        ..Spec::default()
    };
    let report = pr(&h, &spec, "a1", &branch("fix-7"));
    assert_eq!(
        reasons(&report),
        [BlockReason::PrExists, BlockReason::PrExists]
    );

    // Without --branch, nothing is looked up and the PR blocks.
    let spec = Spec {
        timeline: vec![linked_pr(8, "me", "open")],
        ..Spec::default()
    };
    let report = pr(&h, &spec, "a1", &PrOptions::default());
    assert_eq!(reasons(&report), [BlockReason::PrExists]);
}

#[test]
fn pr_blocks_on_human_required_and_missing_approval() {
    let h = harness();
    put_mark(&h, |m| {
        m.scope.pr_text = Restriction::HumanWritten;
        m.scope.needs_prior_approval = true;
    });
    let start_report = start(&h, &Spec::default(), "a1");
    // Approval is only reported on start; human_required is a `gate pr` verdict.
    assert_eq!(start_report.verdict, GateVerdict::Pass);
    assert!(kinds(&start_report).contains(&ObservationKind::ApprovalRequired));

    let spec = Spec {
        comments: vec![comment(4, "lead", "MEMBER", "Sounds good, go ahead.")],
        ..Spec::default()
    };
    let report = pr(&h, &spec, "a1", &PrOptions::default());
    assert_eq!(
        reasons(&report),
        [BlockReason::ApprovalMissing, BlockReason::HumanRequired]
    );
    assert!(kinds(&report).contains(&ObservationKind::ApprovalEvidence));

    let options = PrOptions {
        branch: None,
        approval_url: Some("https://github.com/o/r/issues/7#issuecomment-4".into()),
    };
    let report = pr(&h, &spec, "a1", &options);
    assert_eq!(reasons(&report), [BlockReason::HumanRequired]);
    assert!(report
        .checklist
        .iter()
        .any(|l| l == "Maintainer approval: https://github.com/o/r/issues/7#issuecomment-4"));

    put_mark(&h, |m| m.scope.autonomous_agents = Restriction::Forbidden);
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(reasons(&report), [BlockReason::HumanRequired]);
    assert!(report.blocked_by[0].detail.contains("autonomous_agents"));
}

#[test]
fn pr_blocks_on_every_human_only_mark() {
    type Edit = fn(&mut PolicyMark);
    let cases: [(Edit, &str); 6] = [
        (
            |m| m.scope.pr_text = Restriction::HumanWritten,
            "pr_text: human_written",
        ),
        (
            |m| m.scope.pr_text = Restriction::Forbidden,
            "pr_text: forbidden",
        ),
        (
            |m| m.requirements.push(Requirement::HumanWrittenDescription),
            "requirement: human_written_description",
        ),
        (
            |m| m.scope.autonomous_agents = Restriction::Forbidden,
            "autonomous_agents: forbidden",
        ),
        (|m| m.scope.code = Restriction::Forbidden, "code: forbidden"),
        (
            |m| m.scope.code = Restriction::HumanWritten,
            "code: human_written",
        ),
    ];
    for (i, (edit, why)) in cases.into_iter().enumerate() {
        let h = harness();
        put_mark(&h, |_| {});
        assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
        put_mark(&h, edit);
        let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
        assert!(report.after_pr.is_empty(), "{why}: {:?}", report.after_pr);
        if i == 5 {
            // code: human_written alone is not an AI-only restriction of the PR.
            assert_eq!(report.verdict, GateVerdict::Pass, "{why}");
            continue;
        }
        assert_eq!(reasons(&report), [BlockReason::HumanRequired], "{why}");
        assert!(report.blocked_by[0].detail.contains(why), "{why}");
    }
}

/// Review replies and comments come after the PR, which the human opens:
/// those rules travel with the work as obligations instead of blocking (LI-014).
#[test]
fn pr_reports_reply_and_comment_rules_as_after_pr_obligations() {
    type Edit = fn(&mut PolicyMark);
    let cases: [(Edit, &str, &str); 3] = [
        (
            |m| m.requirements.push(Requirement::HumanWrittenReplies),
            "Replies to reviewers must be written by a human",
            "Replies to reviewers and maintainers must be written by the human; do not draft them",
        ),
        (
            |m| m.scope.comments = Restriction::HumanWritten,
            "Scope comments: human_written",
            "Comments on the issue and the PR must be written by the human; do not draft them",
        ),
        (
            |m| m.scope.comments = Restriction::Forbidden,
            "Scope comments: forbidden",
            "AI must not write comments: do not comment on the issue or the PR, and do not draft comments",
        ),
    ];
    for (edit, checklist, obligation) in cases {
        let h = harness();
        put_mark(&h, edit);
        // `gate start` is unchanged: it passes and lists no obligations.
        let report = start(&h, &Spec::default(), "a1");
        assert_eq!(report.verdict, GateVerdict::Pass, "{obligation}");
        assert!(report.after_pr.is_empty(), "{obligation}");
        assert!(!kinds(&report).contains(&ObservationKind::AfterPrObligation));

        let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
        assert_eq!(
            report.verdict,
            GateVerdict::Pass,
            "{obligation}: {:?}",
            report.blocked_by
        );
        assert_eq!(report.after_pr, [obligation]);
        assert!(
            report.checklist.iter().any(|l| l == checklist),
            "{checklist}: {:?}",
            report.checklist
        );
        let observed: Vec<_> = report
            .observations
            .iter()
            .filter(|o| o.kind == ObservationKind::AfterPrObligation)
            .collect();
        assert_eq!(observed.len(), 1, "{obligation}");
        assert_eq!(observed[0].severity, ObservationSeverity::Info);
        assert!(observed[0].detail.contains(obligation), "{obligation}");
        // `gate pr --json` puts this report in `data`: pin the wire names.
        let data = serde_json::to_value(&report).unwrap();
        assert_eq!(data["after_pr"], json!([obligation]), "{data}");
        assert!(data["observations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["kind"] == "after_pr_obligation" && o["severity"] == "info"));
    }

    // Both rules together list both; a PR-text rule still blocks, and the
    // obligations are still reported alongside the block.
    let h = harness();
    put_mark(&h, |m| {
        m.requirements.push(Requirement::HumanWrittenReplies);
        m.scope.comments = Restriction::HumanWritten;
    });
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(report.after_pr.len(), 2, "{:?}", report.after_pr);

    put_mark(&h, |m| {
        m.requirements.push(Requirement::HumanWrittenReplies);
        m.scope.pr_text = Restriction::HumanWritten;
    });
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(reasons(&report), [BlockReason::HumanRequired]);
    let detail = &report.blocked_by[0].detail;
    assert!(detail.contains("pr_text: human_written"), "{detail}");
    assert!(!detail.contains("human_written_replies"), "{detail}");
    assert_eq!(report.after_pr.len(), 1, "{:?}", report.after_pr);
}

/// `gate start` passes but warns when the mark means `gate pr` will block
/// with `human_required`, listing the same reasons.
#[test]
fn start_warns_when_gate_pr_will_require_a_human() {
    let h = harness();
    put_mark(&h, |m| {
        m.scope.pr_text = Restriction::HumanWritten;
        m.scope.autonomous_agents = Restriction::Forbidden;
    });
    let report = start(&h, &Spec::default(), "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert!(report.claim.is_some());
    let warnings: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.kind == ObservationKind::PrRequiresHuman)
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", report.observations);
    let warning = warnings[0];
    assert_eq!(warning.severity, ObservationSeverity::Warning);
    assert!(
        warning
            .detail
            .contains("pr_text: human_written, autonomous_agents: forbidden"),
        "{}",
        warning.detail
    );
    assert!(
        warning.detail.contains("human_required"),
        "{}",
        warning.detail
    );

    // `gate pr` blocks for exactly those reasons, and does not repeat the warning.
    let blocked = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(reasons(&blocked), [BlockReason::HumanRequired]);
    assert!(blocked.blocked_by[0]
        .detail
        .contains("pr_text: human_written, autonomous_agents: forbidden"));
    assert!(!kinds(&blocked).contains(&ObservationKind::PrRequiresHuman));
}

/// The mark's note carries rules the vocabulary cannot express; `gate pr`
/// lists it in the checklist, `gate start` has no checklist.
#[test]
fn pr_checklist_carries_the_policy_note() {
    let h = harness();
    let note = "Add an `AI-used-for:` trailer; open an issue first";
    put_mark(&h, |m| m.note = note.into());
    let report = start(&h, &Spec::default(), "a1");
    assert!(report.checklist.is_empty());
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    let line = format!("Policy note (read it): {note}");
    assert_eq!(
        report.checklist.iter().filter(|l| **l == line).count(),
        1,
        "{:?}",
        report.checklist
    );

    // An empty note adds no line.
    put_mark(&h, |m| m.note = "  ".into());
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert!(
        !report
            .checklist
            .iter()
            .any(|l| l.starts_with("Policy note")),
        "{:?}",
        report.checklist
    );
}

#[test]
fn start_does_not_warn_for_a_replies_only_mark() {
    let h = harness();
    put_mark(&h, |m| {
        m.requirements = vec![Requirement::HumanWrittenReplies];
        m.scope.comments = Restriction::HumanWritten;
    });
    let report = start(&h, &Spec::default(), "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert!(!kinds(&report).contains(&ObservationKind::PrRequiresHuman));
    let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
}

#[test]
fn code_forbidden_blocks_start_and_pr_with_human_required() {
    let h = harness();
    put_mark(&h, |m| m.scope.code = Restriction::Forbidden);
    let report = start(&h, &Spec::default(), "a1");
    assert_eq!(reasons(&report), [BlockReason::HumanRequired]);
    assert!(report.blocked_by[0].detail.contains("code: forbidden"));

    // A bans stance already says it (before any request); no second reason.
    put_mark(&h, |m| {
        m.stance = Stance::Bans;
        m.scope.code = Restriction::Forbidden;
    });
    let report = h.gate.start(&issue_ref(), &agent("a1")).unwrap();
    h.fixture.assert_drained();
    assert_eq!(reasons(&report), [BlockReason::PolicyBans]);
}

#[test]
fn marks_with_values_from_a_newer_version_block() {
    type Edit = fn(&mut PolicyMark);
    let cases: [(Edit, &str); 5] = [
        (
            |m| m.stance = Stance::Unknown("forbids_bots".into()),
            "stance: forbids_bots",
        ),
        (
            |m| m.scope.pr_text = Restriction::Unknown("ai_reviewed".into()),
            "pr_text: ai_reviewed",
        ),
        (
            |m| m.scope.autonomous_agents = Restriction::Unknown("supervised".into()),
            "autonomous_agents: supervised",
        ),
        (
            |m| m.scope.comments = Restriction::Unknown("ai_reviewed".into()),
            "comments: ai_reviewed",
        ),
        (
            |m| {
                m.requirements
                    .push(Requirement::Unknown(json!({"sign_cla": "v2"})))
            },
            "sign_cla",
        ),
    ];
    for (edit, why) in cases {
        let h = harness();
        put_mark(&h, edit);
        let report = start(&h, &Spec::default(), "a1");
        assert_eq!(reasons(&report), [BlockReason::HumanRequired], "{why}");
        let detail = &report.blocked_by[0].detail;
        assert!(detail.contains(why), "{why}: {detail}");
        assert!(detail.contains("does not understand"), "{detail}");
        assert!(h.gate.claims().list(None).unwrap().is_empty(), "{why}");
        let report = pr(&h, &Spec::default(), "a1", &PrOptions::default());
        assert!(
            reasons(&report).contains(&BlockReason::HumanRequired),
            "{why}"
        );
    }
}

#[test]
fn merged_closing_reference_overrides_a_closed_timeline_state() {
    let h = harness();
    put_mark(&h, |_| {});
    // The timeline's cross-reference says closed (no merged_at); GraphQL says merged.
    let spec = Spec {
        timeline: vec![linked_pr(12, "someone", "closed")],
        closing: vec![closing_pr(12, "someone", "MERGED", "fix-widget")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(reasons(&report), [BlockReason::PrExists]);
    assert!(
        report.blocked_by[0].detail.contains("merged"),
        "{:?}",
        report.blocked_by
    );
    let linked = &report.raw.issue.as_ref().unwrap().linked_prs;
    assert_eq!(linked.len(), 1, "{linked:?}");
    assert_eq!(linked[0].state.as_deref(), Some("merged"));
}

#[test]
fn sidebar_linked_pr_without_timeline_event_blocks() {
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        closing: vec![closing_pr(12, "someone", "OPEN", "fix-widget")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(reasons(&report), [BlockReason::PrExists]);
    assert!(
        report.blocked_by[0].detail.contains("someone"),
        "{:?}",
        report.blocked_by
    );

    // Closed without merging: reported, not blocking.
    let spec = Spec {
        closing: vec![closing_pr(12, "someone", "CLOSED", "fix-widget")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass);
    assert!(kinds(&report).contains(&ObservationKind::ClosedPr));

    // The query asks for open and closed closing references of this issue.
    let requests = h.fixture.requests();
    let query = requests
        .iter()
        .find_map(|r| match r {
            Recorded::Graphql { query, variables }
                if query.contains("closedByPullRequestsReferences") =>
            {
                Some((query.clone(), variables.clone()))
            }
            _ => None,
        })
        .expect("closing references query");
    assert!(query.0.contains("includeClosedPrs: true"));
    assert_eq!(query.1["number"], json!(7));
}

#[test]
fn real_shape_connected_event_blocks() {
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        timeline: vec![connected_pr(12, "open")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(reasons(&report), [BlockReason::PrExists]);

    // GraphQL fills in what the event lacks (author, branch); one entry.
    let spec = Spec {
        timeline: vec![connected_pr(12, "open")],
        closing: vec![closing_pr(12, "someone", "OPEN", "fix-widget")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(reasons(&report), [BlockReason::PrExists]);
    let linked = &report.raw.issue.as_ref().unwrap().linked_prs;
    assert_eq!(linked.len(), 1, "{linked:?}");
    let pr = &linked[0];
    assert_eq!(pr.author.as_deref(), Some("someone"));
    assert_eq!(pr.head_ref.as_deref(), Some("fix-widget"));
}

#[test]
fn cross_referenced_pr_still_blocks_after_a_sidebar_disconnect() {
    let h = harness();
    put_mark(&h, |_| {});
    let mut disconnected = connected_pr(12, "open");
    disconnected["event"] = json!("disconnected");
    let spec = Spec {
        timeline: vec![
            linked_pr(12, "someone", "open"),
            connected_pr(12, "open"),
            disconnected.clone(),
        ],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(reasons(&report), [BlockReason::PrExists]);
    assert!(
        report.blocked_by[0].detail.contains("someone"),
        "{:?}",
        report.blocked_by
    );

    // A sidebar-only link that was disconnected no longer blocks.
    let spec = Spec {
        timeline: vec![connected_pr(12, "open"), disconnected],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a2");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
}

#[test]
fn closing_reference_graphql_errors_fail_closed() {
    let h = harness();
    put_mark(&h, |_| {});
    h.fixture
        .expect_get("/user", ApiResponse::json(200, &json!({"login": "me"})));
    h.fixture.expect_get(
        "/repos/o/r",
        ApiResponse::json(
            200,
            &json!({"full_name": "o/r", "archived": false, "fork": false}),
        ),
    );
    h.fixture
        .expect_get(ISSUE, ApiResponse::json(200, &issue_json(&Spec::default())));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    h.fixture.expect_graphql(ApiResponse::json(
        200,
        &json!({"data": {"repository": {"issue": null}}, "errors": [{"type": "NOT_FOUND", "message": "Could not resolve to an Issue with the number of 7."}]}),
    ));
    let error = h.gate.start(&issue_ref(), &agent("a1")).unwrap_err();
    h.fixture.assert_drained();
    assert!(
        format!("{error:#}").contains("Could not resolve"),
        "{error:#}"
    );
    assert!(h.gate.claims().list(None).unwrap().is_empty());
}

#[test]
fn a_pull_request_ref_is_a_usage_error() {
    let h = harness();
    put_mark(&h, |_| {});
    h.fixture
        .expect_get("/user", ApiResponse::json(200, &json!({"login": "me"})));
    h.fixture.expect_get(
        "/repos/o/r",
        ApiResponse::json(
            200,
            &json!({"full_name": "o/r", "archived": false, "fork": false}),
        ),
    );
    let mut body = issue_json(&Spec::default());
    body["pull_request"] = json!({"html_url": "https://github.com/o/r/pull/7"});
    h.fixture.expect_get(ISSUE, ApiResponse::json(200, &body));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    let error = h.gate.start(&issue_ref(), &agent("a1")).unwrap_err();
    h.fixture.assert_drained();
    let Some(ScoutError::Usage(message)) = ScoutError::find(&error) else {
        panic!("expected a usage error, got {error:#}");
    };
    assert!(message.contains("is a pull request"), "{message}");
    assert_eq!(ScoutError::find(&error).unwrap().exit_code(), 2);
    // Not a gate run: no claim, nothing logged.
    assert!(h.gate.claims().list(None).unwrap().is_empty());
    assert!(store(&h).gate_reports(None).unwrap().is_empty());
}

/// Scripts the full pass path for `spec`, runs `gate start` (or `gate pr`
/// when `pr` is set) as `a1`, and returns its error: a gate that ignored
/// the problem would pass. Checks that the failure was logged as `error`.
fn fails_closed(h: &Harness, spec: &Spec, pr: bool) -> anyhow::Error {
    script(&h.fixture, spec);
    let result = if pr {
        h.gate.pr(&issue_ref(), &agent("a1"), &PrOptions::default())
    } else {
        h.gate.start(&issue_ref(), &agent("a1"))
    };
    let error = match result {
        Ok(report) => panic!(
            "gate did not fail closed: {:?} {:?}",
            report.verdict, report.blocked_by
        ),
        Err(error) => error,
    };
    assert!(format!("{error:#}").contains("failed closed"), "{error:#}");
    let log = store(h).gate_reports(Some(&issue_ref())).unwrap();
    assert_eq!(log.last().unwrap().verdict, GateVerdict::Error);
    error
}

/// `what` (`repository o/r` or `issue o/r#7`) is reported as now `to`.
fn assert_moved(error: &anyhow::Error, what: &str, to: &str) {
    assert!(
        matches!(ScoutError::find(error), Some(ScoutError::NotFound { .. })),
        "{error:#}"
    );
    assert_eq!(ScoutError::find(error).unwrap().exit_code(), 1);
    let message = format!("{error:#}");
    assert!(
        message.contains(&format!("{what} is now {to}")),
        "{message}"
    );
    assert!(
        message.contains(&format!("re-run the gate on {to}")),
        "{message}"
    );
}

#[test]
fn repository_moved_to_another_owner_fails_closed_on_gate_start() {
    let h = harness();
    // The old owner allows AI work; the new one bans it. The mark of the old
    // name must not decide for the moved repository.
    put_mark(&h, |_| {});
    put_mark(&h, |mark| {
        mark.target = MarkTarget::Repo("neworg/r".parse().unwrap());
        mark.stance = Stance::Bans;
    });
    // `gh` follows the 301 of `GET /repos/o/r`: the answer names the new home.
    let spec = Spec {
        full_name: Some("neworg/r"),
        repository_url: Some("https://api.github.com/repos/neworg/r"),
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, false);
    assert_moved(&error, "repository o/r", "neworg/r");
    assert!(h.gate.claims().list(None).unwrap().is_empty());
}

#[test]
fn issue_answered_from_another_repository_fails_closed() {
    // The repository answer still names o/r, but the issue's own
    // `repository_url` says it lives elsewhere now (same number).
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        repository_url: Some("https://api.github.com/repos/neworg/r"),
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, false);
    assert_moved(&error, "issue o/r#7", "neworg/r#7");
    assert!(h.gate.claims().list(None).unwrap().is_empty());
}

#[test]
fn repository_moved_to_another_owner_fails_closed_on_gate_pr() {
    let h = harness();
    put_mark(&h, |_| {});
    // The claim is held: without the move, `gate pr` would pass.
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    // Only the repository answer names the new home (the issue's `html_url`
    // still says o/r).
    let spec = Spec {
        full_name: Some("neworg/r"),
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, true);
    assert_moved(&error, "repository o/r", "neworg/r");

    // Only the issue answer names the new home.
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let spec = Spec {
        repository_url: Some("https://api.github.com/repos/neworg/r"),
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, true);
    assert_moved(&error, "issue o/r#7", "neworg/r#7");
}

#[test]
fn case_only_repository_name_difference_still_passes() {
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        full_name: Some("O/R"),
        repository_url: Some("https://api.github.com/repos/O/R"),
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    let report = pr(&h, &spec, "a1", &PrOptions::default());
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
}

#[test]
fn repository_answer_without_full_name_fails_closed() {
    // Without `full_name` the gate cannot tell whether `gh` followed a
    // redirect to another repository.
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        full_name: None,
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, false);
    assert!(format!("{error:#}").contains("no full_name"), "{error:#}");
    assert!(h.gate.claims().list(None).unwrap().is_empty());

    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let error = fails_closed(&h, &spec, true);
    assert!(format!("{error:#}").contains("no full_name"), "{error:#}");
}

#[test]
fn issue_answer_naming_no_repository_fails_closed() {
    // Neither `repository_url` nor a usable `html_url`: the gate cannot tell
    // which repository answered.
    for html_url in [None, Some("not a url")] {
        let h = harness();
        put_mark(&h, |_| {});
        let spec = Spec {
            repository_url: None,
            html_url,
            ..Spec::default()
        };
        let error = fails_closed(&h, &spec, false);
        assert!(
            format!("{error:#}").contains("names no repository"),
            "{html_url:?}: {error:#}"
        );
        assert!(h.gate.claims().list(None).unwrap().is_empty());
    }
}

#[test]
fn issue_urls_naming_different_repositories_fail_closed() {
    // `repository_url` still says o/r but `html_url` names another
    // repository: either may be the stale one, so neither is preferred.
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        repository_url: Some("https://api.github.com/repos/o/r"),
        html_url: Some("https://github.com/neworg/r/issues/7"),
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, false);
    assert_moved(&error, "issue o/r#7", "neworg/r#7");
    assert!(h.gate.claims().list(None).unwrap().is_empty());
}

#[test]
fn more_closing_references_than_one_page_fail_closed() {
    // An open PR from someone else may sit on the unread page.
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        closing: vec![closing_pr(12, "someone", "CLOSED", "fix-widget")],
        closing_has_next: true,
        ..Spec::default()
    };
    let error = fails_closed(&h, &spec, false);
    assert!(
        format!("{error:#}").contains("closing references"),
        "{error:#}"
    );
    assert!(h.gate.claims().list(None).unwrap().is_empty());

    // The query asks whether more pages remain.
    let query = h
        .fixture
        .requests()
        .into_iter()
        .find_map(|r| match r {
            Recorded::Graphql { query, .. } if query.contains("closedByPullRequestsReferences") => {
                Some(query)
            }
            _ => None,
        })
        .expect("closing references query");
    assert!(query.contains("pageInfo"), "{query}");
    assert!(query.contains("hasNextPage"), "{query}");

    // `gate pr` too, with the claim held.
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let spec = Spec {
        closing_has_next: true,
        ..Spec::default()
    };
    fails_closed(&h, &spec, true);
}

#[test]
fn closing_references_without_page_info_fail_closed() {
    let h = harness();
    put_mark(&h, |_| {});
    h.fixture
        .expect_get("/user", ApiResponse::json(200, &json!({"login": "me"})));
    h.fixture.expect_get(
        "/repos/o/r",
        ApiResponse::json(
            200,
            &json!({"full_name": "o/r", "archived": false, "fork": false}),
        ),
    );
    h.fixture
        .expect_get(ISSUE, ApiResponse::json(200, &issue_json(&Spec::default())));
    h.fixture
        .expect_get(TIMELINE, ApiResponse::json(200, &json!([])));
    h.fixture.expect_graphql(ApiResponse::json(
        200,
        &json!({"data": {"repository": {"issue": {"closedByPullRequestsReferences": {"nodes": []}}}}}),
    ));
    // The rest of the pass path: ignoring the missing pageInfo would pass.
    h.fixture.expect_get(ORG_HEAD, not_found());
    h.fixture.expect_get(REPO_HEAD, not_found());
    let error = h.gate.start(&issue_ref(), &agent("a1")).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("failed closed"), "{message}");
    assert!(message.contains("pageInfo"), "{message}");
    assert!(h.gate.claims().list(None).unwrap().is_empty());
}

#[test]
fn network_down_fails_closed_even_with_a_warm_cache() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let claim_before = h.gate.claims().list(None).unwrap();

    h.fixture
        .expect_get("/user", ApiResponse::json(200, &json!({"login": "me"})));
    h.fixture
        .expect_get("/repos/o/r", ApiResponse::not_modified());
    h.fixture.expect_network_down(ISSUE);
    let error = h.gate.start(&issue_ref(), &agent("a1")).unwrap_err();
    h.fixture.assert_drained();
    assert!(matches!(
        ScoutError::find(&error),
        Some(ScoutError::NetworkUnavailable { .. })
    ));
    assert!(format!("{error:#}").contains("failed closed"));

    let log = store(&h).gate_reports(Some(&issue_ref())).unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1].verdict, GateVerdict::Error);
    assert!(log[1].error.as_deref().unwrap().contains("network"));
    // The lease was not renewed by the failed gate.
    assert_eq!(h.gate.claims().list(None).unwrap(), claim_before);

    // `/user` failing is an error too.
    h.fixture.expect_network_down("/user");
    assert!(h.gate.start(&issue_ref(), &agent("a1")).is_err());
}

#[test]
fn not_modified_counts_as_live_confirmation() {
    let h = harness();
    put_mark(&h, |_| {});
    let first = start(&h, &Spec::default(), "a1");
    assert_eq!(first.verdict, GateVerdict::Pass);

    h.fixture
        .expect_get("/user", ApiResponse::json(200, &json!({"login": "me"})));
    for path in ["/repos/o/r", ISSUE, TIMELINE] {
        h.fixture.expect_get(path, ApiResponse::not_modified());
    }
    h.fixture.expect_graphql(closing_answer(&[]));
    h.fixture.expect_get(ORG_HEAD, not_found());
    h.fixture.expect_get(REPO_HEAD, not_found());
    let before = h.gateway.metrics();
    let report = h.gate.start(&issue_ref(), &agent("a1")).unwrap();
    h.fixture.assert_drained();
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(
        report.raw.issue.as_ref().unwrap().row.title,
        "Widget crashes"
    );
    let after = h.gateway.metrics();
    assert_eq!(after.requests - before.requests, 7);
    assert_eq!(after.served_304 - before.served_304, 3);
    // Revalidation, not a cache read: the conditional requests went out.
    let revalidated = h.fixture.requests()[8..11]
        .iter()
        .all(|r| matches!(r, Recorded::Get(req) if req.if_none_match.is_some()));
    assert!(revalidated);
    // Renewed, not re-acquired.
    let claim = report.claim.unwrap();
    assert_eq!(claim.claimed_at, first.claim.unwrap().claimed_at);
}

#[test]
fn helpers() {
    assert!(looks_like_claim("Hi! I\u{2019}ll take this one."));
    assert!(looks_like_claim("/assign"));
    assert!(!looks_like_claim("This also happens on Windows."));
    assert_eq!(
        pull_api_path("https://github.com/o/r/pull/12").as_deref(),
        Some("/repos/o/r/pulls/12")
    );
    assert_eq!(pull_api_path("https://github.com/o/r/issues/12"), None);
    assert_eq!(pull_api_path("https://evil.example/o/r/pull/12"), None);
}

#[test]
fn submitted_claim_blocks_other_agents_and_gate_pr_keeps_working() {
    let h = harness();
    put_mark(&h, |_| {});
    assert_eq!(start(&h, &Spec::default(), "a1").verdict, GateVerdict::Pass);
    let pr_url = "https://github.com/o/r/pull/9";
    h.gate
        .claims()
        .submit(&issue_ref(), &agent("a1"), pr_url)
        .unwrap();

    // Another agent still gets the existing claimed-by-other reason.
    let other = start_local(&h, "a2");
    assert_eq!(reasons(&other), [BlockReason::ClaimedByOther]);
    assert!(other.claim.is_none());
    let other_pr = pr_local(&h, "a2", &PrOptions::default());
    assert_eq!(reasons(&other_pr), [BlockReason::ClaimedByOther]);

    // The holder's `gate pr` still finds the held claim, and keeps it submitted.
    let mine = pr(&h, &Spec::default(), "a1", &branch("fix-7"));
    assert_eq!(mine.verdict, GateVerdict::Pass, "{:?}", mine.blocked_by);
    let claim = mine.claim.as_ref().expect("held claim");
    assert_eq!(claim.status, ClaimStatus::Submitted);
    assert_eq!(claim.pr_url.as_deref(), Some(pr_url));
    assert_eq!(claim.branch.as_deref(), Some("fix-7"));

    // A repeated `gate start` by the holder renews without un-submitting.
    let again = start(&h, &Spec::default(), "a1");
    assert_eq!(again.verdict, GateVerdict::Pass, "{:?}", again.blocked_by);
    assert_eq!(again.claim.unwrap().status, ClaimStatus::Submitted);
}

/// `who` held the claim, recorded `pr_url` with `claim submit`, and the lease
/// lapsed (written with past timestamps, as a real lapse leaves it).
fn lapsed_submission(h: &Harness, who: &str, pr_url: &str) {
    let past = Utc::now() - TimeDelta::days(3);
    let until = past + TimeDelta::days(1);
    let mut store = store(h);
    store
        .claim_issue(&issue_ref(), &agent(who), past, until, Some("fix-7"))
        .unwrap();
    store
        .submit_claim(&issue_ref(), &agent(who), past, until, pr_url)
        .unwrap()
        .expect("submitted");
}

const OWN_PR: &str = "https://github.com/o/r/pull/8";

#[test]
fn start_recovers_a_lapsed_claim_on_your_own_submitted_pr() {
    let h = harness();
    put_mark(&h, |_| {});
    lapsed_submission(&h, "a1", OWN_PR);
    assert!(h.gate.claims().list(None).unwrap().is_empty(), "lapsed");

    let spec = Spec {
        timeline: vec![linked_pr(8, "me", "open")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    let claim = report.claim.as_ref().expect("claim recovered");
    assert_eq!(claim.agent, agent("a1"));
    assert_eq!(claim.status, ClaimStatus::Submitted);
    assert_eq!(claim.pr_url.as_deref(), Some(OWN_PR));
    assert!(claim.lease_until > Utc::now());
    let observed = kinds(&report);
    assert!(
        observed.contains(&ObservationKind::OwnPrExcluded),
        "{observed:?}"
    );
    assert!(
        observed.contains(&ObservationKind::ClaimRecovered),
        "{observed:?}"
    );
    let recovered = report
        .observations
        .iter()
        .find(|o| o.kind == ObservationKind::ClaimRecovered)
        .unwrap();
    assert_eq!(recovered.url.as_deref(), Some(OWN_PR));

    // The listing is truthful: one live, submitted claim with the PR.
    let live = h.gate.claims().list(None).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].status, ClaimStatus::Submitted);
    assert_eq!(live[0].pr_url.as_deref(), Some(OWN_PR));
    // The logged report carries the recovered claim.
    let log = store(&h).gate_reports(Some(&issue_ref())).unwrap();
    assert_eq!(log.last().unwrap().claim, report.claim);

    // It holds against others again (before any request), and the holder's
    // `gate pr` works.
    let other = start_local(&h, "a2");
    assert_eq!(reasons(&other), [BlockReason::ClaimedByOther]);
    let spec_pr = Spec {
        pulls: vec![pull(8, "me", "fix-7")],
        ..spec.clone()
    };
    let mine = pr(&h, &spec_pr, "a1", &branch("fix-7"));
    assert_eq!(mine.verdict, GateVerdict::Pass, "{:?}", mine.blocked_by);
    assert_eq!(mine.claim.unwrap().status, ClaimStatus::Submitted);

    // The recovered claim renews like any held claim and stays submitted.
    let renewed = h.gate.claims().renew(&issue_ref(), &agent("a1")).unwrap();
    assert_eq!(renewed.status, ClaimStatus::Submitted);
    assert_eq!(renewed.pr_url.as_deref(), Some(OWN_PR));

    // The exception is for a lapsed claim only: while the claim is live,
    // `gate start` treats the linked PR as before.
    let again = start(&h, &spec, "a1");
    assert_eq!(reasons(&again), [BlockReason::PrExists]);
    assert!(!kinds(&again).contains(&ObservationKind::ClaimRecovered));
}

#[test]
fn recovery_matches_case_insensitive_logins_and_closing_references() {
    let h = harness();
    put_mark(&h, |_| {});
    // Stored in canonical form by `claim submit`; the PR is found only as a
    // closing reference, with a differently cased login and repository.
    lapsed_submission(&h, "a1", OWN_PR);
    let spec = Spec {
        viewer: "Me",
        closing: vec![json!({
            "number": 8,
            "url": "https://github.com/O/R/pull/8",
            "state": "OPEN",
            "author": {"login": "me"},
            "headRefName": "fix-7",
            "merged": false,
        })],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(report.claim.unwrap().status, ClaimStatus::Submitted);
}

#[test]
fn recovery_when_both_reads_say_open_and_disagreeing_reads_still_block_others() {
    // Both reads report the own PR open: recovered.
    let h = harness();
    put_mark(&h, |_| {});
    lapsed_submission(&h, "a1", OWN_PR);
    let spec = Spec {
        timeline: vec![linked_pr(8, "me", "open")],
        closing: vec![closing_pr(8, "me", "OPEN", "fix-7")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(report.verdict, GateVerdict::Pass, "{:?}", report.blocked_by);
    assert_eq!(report.claim.unwrap().status, ClaimStatus::Submitted);

    // Unchanged for others' PRs: timeline open + GraphQL closed blocks, and
    // the merged state shown is the blocking `open`.
    let h = harness();
    put_mark(&h, |_| {});
    let spec = Spec {
        timeline: vec![linked_pr(8, "someone", "open")],
        closing: vec![closing_pr(8, "someone", "CLOSED", "x")],
        ..Spec::default()
    };
    let report = start(&h, &spec, "a1");
    assert_eq!(reasons(&report), [BlockReason::PrExists]);
    let linked = &report.raw.issue.as_ref().unwrap().linked_prs;
    assert_eq!(linked[0].state.as_deref(), Some("open"));
}

#[test]
fn recovery_fails_closed_unless_it_is_demonstrably_your_own_pr() {
    type Setup = fn(&Harness) -> (Spec, &'static str);
    let cases: Vec<(&str, Setup, Vec<BlockReason>)> = vec![
        (
            "another agent's lapsed submission",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a2",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "a different PR URL was submitted",
            |h| {
                lapsed_submission(h, "a1", "https://github.com/o/r/pull/9");
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the PR is in another repository with the same number",
            |h| {
                lapsed_submission(h, "a1", "https://github.com/x/r/pull/8");
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the PR author is someone else",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "someone", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the PR author is unknown",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![connected_pr(8, "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the authenticated user is someone else",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        viewer: "someone",
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "a second linked PR by someone else",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open"), linked_pr(9, "someone", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the own PR was merged",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        closing: vec![closing_pr(8, "me", "MERGED", "fix-7")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the timeline says open but the closing reference says closed",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        closing: vec![closing_pr(8, "me", "CLOSED", "fix-7")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the timeline says closed but the closing reference says open",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "closed")],
                        closing: vec![closing_pr(8, "me", "OPEN", "fix-7")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the timeline says open but the closing reference says merged",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        closing: vec![closing_pr(8, "me", "MERGED", "fix-7")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "another agent now holds the claim",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                h.gate.claims().acquire(&issue_ref(), &agent("a2")).unwrap();
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            // Blocked before any request: the PR is never read.
            vec![BlockReason::ClaimedByOther],
        ),
        (
            "another agent claimed after the lapse (and lapsed too)",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                let past = Utc::now() - TimeDelta::hours(2);
                store(h)
                    .claim_issue(
                        &issue_ref(),
                        &agent("a2"),
                        past,
                        past + TimeDelta::hours(1),
                        None,
                    )
                    .unwrap();
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the submitted claim was released, not lapsed",
            |h| {
                assert!(h.gate.claims().acquire(&issue_ref(), &agent("a1")).is_ok());
                h.gate
                    .claims()
                    .submit(&issue_ref(), &agent("a1"), OWN_PR)
                    .unwrap();
                assert!(h.gate.claims().release(&issue_ref(), &agent("a1")).unwrap());
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "the lapsed claim never recorded a PR",
            |h| {
                let past = Utc::now() - TimeDelta::days(3);
                store(h)
                    .claim_issue(
                        &issue_ref(),
                        &agent("a1"),
                        past,
                        past + TimeDelta::days(1),
                        Some("fix-7"),
                    )
                    .unwrap();
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::PrExists],
        ),
        (
            "every other check still applies (forbidden label)",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                put_mark(h, |m| m.scope.forbidden_labels = vec!["bug".into()]);
                (
                    Spec {
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::ForbiddenLabel],
        ),
        (
            "every other check still applies (closed issue)",
            |h| {
                lapsed_submission(h, "a1", OWN_PR);
                (
                    Spec {
                        state: "closed",
                        timeline: vec![linked_pr(8, "me", "open")],
                        ..Spec::default()
                    },
                    "a1",
                )
            },
            vec![BlockReason::IssueClosed],
        ),
    ];
    for (name, setup, expected) in cases {
        let h = harness();
        put_mark(&h, |_| {});
        let (spec, who) = setup(&h);
        let before = h.gate.claims().list(None).unwrap();
        let report = if expected == [BlockReason::ClaimedByOther] {
            start_local(&h, who)
        } else {
            start(&h, &spec, who)
        };
        let mut got = reasons(&report);
        got.sort_by_key(ToString::to_string);
        let mut want = expected.clone();
        want.sort_by_key(ToString::to_string);
        assert_eq!(got, want, "{name}: {:?}", report.blocked_by);
        assert_eq!(report.verdict, GateVerdict::Blocked, "{name}");
        assert!(report.claim.is_none(), "{name}");
        assert!(
            !kinds(&report).contains(&ObservationKind::ClaimRecovered),
            "{name}"
        );
        // Nothing was acquired or restored.
        assert_eq!(h.gate.claims().list(None).unwrap(), before, "{name}");
    }
}

#[test]
fn gate_log_lists_newest_first_with_filter_limit_and_full() {
    let h = harness();
    put_mark(&h, |_| {});
    start(&h, &Spec::default(), "a1");
    start_local(&h, "a2");
    pr(&h, &Spec::default(), "a1", &PrOptions::default());
    // Released, so a3's gate goes live (a held claim would block it first).
    assert!(h.gate.claims().release(&issue_ref(), &agent("a1")).unwrap());
    h.fixture.expect_network_down("/user");
    assert!(h.gate.start(&issue_ref(), &agent("a3")).is_err());
    h.fixture.assert_drained();
    let requests = h.fixture.request_count();

    let entries = store(&h).gate_log(None, 20, false).unwrap();
    let summary: Vec<_> = entries
        .iter()
        .map(|e| (e.kind.as_str(), e.agent.as_str(), e.verdict.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            ("start", "a3", "error"),
            ("pr", "a1", "pass"),
            ("start", "a2", "blocked"),
            ("start", "a1", "pass"),
        ]
    );
    assert!(entries.windows(2).all(|w| w[0].id > w[1].id));
    assert!(entries.iter().all(|e| e.issue == issue_ref()));
    assert!(entries.iter().all(|e| e.report.is_none()));
    assert_eq!(entries[2].reasons.len(), 1);
    assert_eq!(entries[2].reasons[0].reason, BlockReason::ClaimedByOther);
    assert!(entries[0].error.as_deref().unwrap().contains("network"));
    assert_eq!(entries[1].error, None);

    // Limit keeps the newest; the filter matches the issue case-insensitively.
    let newest = store(&h).gate_log(None, 2, false).unwrap();
    assert_eq!(newest, entries[..2]);
    let upper: IssueRef = "O/R#7".parse().unwrap();
    assert_eq!(
        store(&h).gate_log(Some(&upper), 20, false).unwrap(),
        entries
    );
    let elsewhere: IssueRef = "o/r#8".parse().unwrap();
    assert!(store(&h)
        .gate_log(Some(&elsewhere), 20, false)
        .unwrap()
        .is_empty());

    // `full` adds the stored snapshot: the whole report.
    let full = store(&h).gate_log(None, 20, true).unwrap();
    let logged = store(&h).gate_reports(None).unwrap();
    for (entry, report) in full.iter().zip(logged.iter().rev()) {
        let snapshot: GateReport =
            serde_json::from_value(entry.report.clone().expect("snapshot")).unwrap();
        assert_eq!(&snapshot, report);
        // The listed `as_of` is the indexed column (whole seconds).
        assert_eq!(entry.as_of.timestamp(), report.as_of.timestamp());
    }
    // Reading the log sends nothing.
    assert_eq!(h.fixture.request_count(), requests);
}

#[test]
fn last_gate_is_the_newest_decision_by_that_agent_on_that_issue() {
    let mut store = Store::memory().unwrap();
    let issue = issue_ref();
    assert_eq!(store.last_gate(&issue, &agent("a1")).unwrap(), None);

    let logged = |kind: &str, who: &str, issue: &str, verdict: &str, extra: Value| {
        let mut report = json!({
            "kind": kind,
            "issue": issue,
            "agent": who,
            "verdict": verdict,
            "raw": {},
            "as_of": "2026-11-20T12:00:00Z",
        });
        report
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<GateReport>(report).unwrap()
    };
    store
        .log_gate(&logged("start", "a1", "o/r#7", "pass", json!({})))
        .unwrap();
    let blocked = json!({
        "blocked_by": [{ "reason": "approval_missing", "detail": "no approval" }],
    });
    store
        .log_gate(&logged("pr", "a1", "o/r#7", "blocked", blocked))
        .unwrap();
    // Newer rows by another agent, or on another issue, do not count.
    store
        .log_gate(&logged(
            "start",
            "a2",
            "o/r#7",
            "error",
            json!({ "error": "network unavailable" }),
        ))
        .unwrap();
    store
        .log_gate(&logged("start", "a1", "o/r#8", "pass", json!({})))
        .unwrap();

    let last = store.last_gate(&issue, &agent("a1")).unwrap().unwrap();
    assert_eq!(last.kind, "pr");
    assert_eq!(last.agent, agent("a1"));
    assert_eq!(last.issue, issue);
    assert_eq!(last.verdict, "blocked");
    assert_eq!(last.reasons.len(), 1);
    assert_eq!(last.reasons[0].reason, BlockReason::ApprovalMissing);
    assert_eq!(last.error, None);
    assert_eq!(last.as_of.to_rfc3339(), "2026-11-20T12:00:00+00:00");
    // The evidence snapshot is never attached.
    assert_eq!(last.report, None);
    // The same entry `gate log` lists for that row.
    let listed = store.gate_log(Some(&issue), 20, false).unwrap();
    assert_eq!(listed.iter().find(|e| e.agent == agent("a1")), Some(&last));

    let other = store.last_gate(&issue, &agent("a2")).unwrap().unwrap();
    assert_eq!(other.verdict, "error");
    assert_eq!(other.error.as_deref(), Some("network unavailable"));
    assert_eq!(store.last_gate(&issue, &agent("a3")).unwrap(), None);
    // Issue refs match case-insensitively, as in `gate log`.
    let upper: IssueRef = "O/R#7".parse().unwrap();
    assert_eq!(store.last_gate(&upper, &agent("a1")).unwrap(), Some(last));

    // `issue show`: the newest decision on the issue by any agent.
    let latest = store.latest_gate(&issue).unwrap().unwrap();
    assert_eq!(latest, other);
    assert_eq!(store.latest_gate(&upper).unwrap(), Some(other));
    let unseen: IssueRef = "o/r#9".parse().unwrap();
    assert_eq!(store.latest_gate(&unseen).unwrap(), None);
}
