//! Command handlers, one file per command group. Each file owns its clap
//! arguments and a `run(ctx, …) -> Result<Report>` handler.
//!
//! Handlers must fill `report.meta.reminders` for every repository they touch
//! (§5) and set `report.exit` for changes (10) or blocked gates (20).

pub mod cache;
pub mod candidates;
pub mod claim;
pub mod config;
pub mod discover;
pub mod doctor;
pub mod gate;
pub mod issue;
pub mod policy;
pub mod quota;
pub mod repo;
pub mod status;
pub mod sync;
pub mod track;

use crate::args::{Cli, Command};
use crate::render::Report;
use anyhow::Result;
use chrono::{DateTime, Utc};
use contrib_scout_core::config::{
    default_config_path, default_db_path, Config, ConfigFile, TransportKind,
};
use contrib_scout_core::coordinator::SqliteCoordinator;
use contrib_scout_core::envelope::Meta;
use contrib_scout_core::gateway::{Budget, Gateway, HostPolicy};
use contrib_scout_core::store::{SharedStore, Store};
use contrib_scout_core::transport::{GhTransport, HttpTransport, Transport};
use contrib_scout_core::{AgentId, Freshness, ScoutError};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

/// Per-invocation context. Everything is resolved lazily so stubs and
/// `config` never open the database.
pub struct Context<'a> {
    pub cli: &'a Cli,
    pub now: DateTime<Utc>,
    /// The store opened by [`Context::services`], if any: [`run`] copies its
    /// shared quota snapshots into `meta.quota` after the command.
    services_store: RefCell<Option<SharedStore>>,
    /// The gateway built by [`Context::services`], if any: a failed
    /// command's error envelope reports the requests it sent.
    services_gateway: RefCell<Option<Arc<Gateway>>>,
    /// Replaces the configured transport (tests only; `None` in the binary).
    transport: Option<Arc<dyn Transport>>,
}

#[allow(dead_code)] // helpers for the handlers filled in by later steps
impl Context<'_> {
    pub fn freshness(&self) -> Freshness {
        self.cli.freshness()
    }

    pub fn config_file(&self) -> Result<ConfigFile> {
        let path = match &self.cli.config {
            Some(path) => path.clone(),
            None => default_config_path()?,
        };
        Ok(ConfigFile::new(path))
    }

    pub fn config(&self) -> Result<Config> {
        self.config_file()?.load()
    }

    pub fn db_path(&self) -> Result<PathBuf> {
        match &self.cli.db {
            Some(path) => Ok(path.clone()),
            None => default_db_path(),
        }
    }

    pub fn open_store(&self) -> Result<Store> {
        Store::open(self.db_path()?)
    }

    /// `--agent` / `CONTRIB_SCOUT_AGENT`. Required by commands that write
    /// claims or mark history.
    pub fn agent(&self) -> Result<AgentId> {
        self.cli.agent.clone().ok_or_else(|| {
            ScoutError::Usage(
                "an agent id is required; pass --agent ID or set CONTRIB_SCOUT_AGENT".into(),
            )
            .into()
        })
    }

    /// Request cap: `--max-requests`, else config `max_requests`.
    pub fn max_requests(&self, config: &Config) -> u32 {
        self.cli.max_requests.unwrap_or(config.max_requests)
    }

    /// Agent id for request logging and quota attribution: `--agent` /
    /// `CONTRIB_SCOUT_AGENT`, else `anonymous`. Commands that write claims or
    /// marks must use [`Context::agent`] instead, which requires an id.
    pub fn agent_or_anonymous(&self) -> AgentId {
        self.cli
            .agent
            .clone()
            .unwrap_or_else(|| "anonymous".parse().expect("valid agent id"))
    }

    /// Opens the shared store and builds the one outbound [`Gateway`] for this
    /// invocation: configured transport, shared-quota coordinator, response
    /// cache, per-invocation budget. Every command that talks to GitHub uses
    /// this; nothing else may build its own transport (design §3, §9).
    pub fn services(&self) -> Result<Services> {
        let config = self.config()?;
        let store = self.open_store()?.shared();
        let transport: Arc<dyn Transport> = match (&self.transport, &config.transport) {
            (Some(transport), _) => transport.clone(),
            (None, TransportKind::Gh) => Arc::new(GhTransport::new(&config.gh_path)),
            (None, TransportKind::Http) => {
                Arc::new(HttpTransport::new(None).with_gh(&config.gh_path))
            }
        };
        let coordinator = Arc::new(SqliteCoordinator::from_config(
            store.clone(),
            self.agent_or_anonymous(),
            &config,
        ));
        let policy = HostPolicy {
            rate_per_second: config.api_rate,
            burst: config.api_burst,
            ..HostPolicy::default()
        };
        let gateway = Gateway::new(transport, policy, Budget::new(self.max_requests(&config)))
            .with_coordinator(coordinator)
            .with_cache(store.clone())
            .with_lock_wait(config.lock_wait());
        let gateway = Arc::new(gateway);
        *self.services_store.borrow_mut() = Some(store.clone());
        *self.services_gateway.borrow_mut() = Some(gateway.clone());
        Ok(Services {
            config,
            store,
            gateway,
        })
    }

    /// The `meta` of this invocation's error envelope: the requests sent and
    /// answered `304` before the failure (when a gateway was built) and the
    /// shared quota as it stands. Best effort: a quota that cannot be read
    /// leaves `quota` empty rather than hide the error being reported.
    fn failure_meta(&self) -> Meta {
        let mut meta = Meta::default();
        if let Some(gateway) = self.services_gateway.borrow().as_ref() {
            let metrics = gateway.metrics();
            meta.requests = metrics.requests;
            meta.served_304 = metrics.served_304;
        }
        if let Some(store) = self.services_store.borrow().as_ref() {
            let store = store.lock().unwrap_or_else(PoisonError::into_inner);
            meta.quota = store.quotas().unwrap_or_default();
        }
        meta
    }
}

/// What a network-capable command needs. Copy `gateway.metrics()` into
/// `report.meta` (`requests`, `served_304`) before returning; `meta.quota`
/// is filled by [`run`].
#[allow(dead_code)] // consumed by the handlers filled in by later steps
pub struct Services {
    pub config: Config,
    pub store: SharedStore,
    pub gateway: Arc<Gateway>,
}

/// A failed command: the error, and the `meta` of its error envelope
/// (`requests`, `served_304` and `quota` as they stood when it failed).
pub struct Failure {
    pub error: anyhow::Error,
    pub meta: Meta,
}

pub fn run(cli: &Cli) -> Result<Report, Failure> {
    run_with(cli, None)
}

/// [`run`], with `transport` (when given) in place of the configured one.
fn run_with(cli: &Cli, transport: Option<Arc<dyn Transport>>) -> Result<Report, Failure> {
    let mut ctx = Context {
        cli,
        now: Utc::now(),
        services_store: RefCell::new(None),
        services_gateway: RefCell::new(None),
        transport,
    };
    let result = dispatch(&mut ctx).and_then(|report| finish(&ctx, report));
    result.map_err(|error| Failure {
        meta: ctx.failure_meta(),
        error,
    })
}

fn dispatch(ctx: &mut Context<'_>) -> Result<Report> {
    let cli = ctx.cli;
    match &cli.command {
        Command::Discover(args) => discover::run(ctx, args),
        Command::Repo(command) => repo::run(ctx, command),
        Command::Policy(command) => policy::run(ctx, command),
        Command::Candidates(args) => candidates::run(ctx, args),
        Command::Issue(command) => issue::run(ctx, command),
        Command::Gate(command) => gate::run(ctx, command),
        Command::Claim(command) => claim::run(ctx, command),
        Command::Status(args) => status::run(ctx, args),
        Command::Track(command) => track::run(ctx, command),
        Command::Sync(args) => sync::run(ctx, args),
        Command::Quota => quota::run(ctx),
        Command::Cache(command) => cache::run(ctx, command),
        Command::Config(command) => config::run(ctx, command),
        Command::Doctor(args) => doctor::run(ctx, args),
    }
}

/// What a successful command's report gets afterwards: the shared quota
/// (for every command that built `Services`; `quota` fills it itself) as it
/// stands after its requests, and `as_of` when the command set none.
fn finish(ctx: &Context<'_>, mut report: Report) -> Result<Report> {
    if let Some(store) = ctx.services_store.take() {
        if report.meta.quota.is_empty() {
            let store = store.lock().unwrap_or_else(PoisonError::into_inner);
            report.meta.quota = store.quotas()?;
        }
    }
    if report.meta.as_of.is_none() {
        report.meta.as_of = Some(ctx.now);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    //! The error envelope's `meta` after a failed command, against
    //! `FixtureTransport` (the binary builds only the gh/HTTP transports).
    use super::*;
    use clap::Parser;
    use contrib_scout_core::envelope::ErrorInfo;
    use contrib_scout_core::transport::{ApiResponse, FixtureTransport};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// `contrib-scout --json --db … --config … ARGS` in a fresh directory.
    fn cli(name: &str, args: &[&str]) -> Cli {
        cli_at(&root(name), args)
    }

    /// A fresh directory for one test's database and configuration.
    fn root(name: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "contrib-scout-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// As [`cli`], with the database and configuration in `root`.
    fn cli_at(root: &std::path::Path, args: &[&str]) -> Cli {
        let db = root.join("scout.db");
        let config = root.join("config.toml");
        let mut all = vec![
            "contrib-scout",
            "--json",
            "--db",
            db.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ];
        all.extend_from_slice(args);
        Cli::try_parse_from(all).unwrap()
    }

    /// GitHub's rate-limit headers, as the shared quota records them.
    fn with_quota(response: ApiResponse) -> ApiResponse {
        response
            .header("x-ratelimit-limit", "5000")
            .header("x-ratelimit-remaining", "4321")
            .header("x-ratelimit-reset", "1900000000")
            .header("x-ratelimit-resource", "core")
    }

    fn failure(cli: &Cli, fixture: Arc<FixtureTransport>) -> Failure {
        match run_with(cli, Some(fixture)) {
            Ok(report) => panic!("expected a failure, got {}", report.data),
            Err(failure) => failure,
        }
    }

    #[test]
    fn a_live_404_reports_its_request_and_the_quota() {
        let fixture = Arc::new(FixtureTransport::new());
        fixture.expect_get(
            "/repos/o/r/issues/99999999",
            with_quota(ApiResponse::json(404, &json!({"message": "Not Found"}))),
        );
        let cli = cli("error-meta-404", &["issue", "show", "o/r#99999999"]);
        let failure = failure(&cli, fixture.clone());
        fixture.assert_drained();
        assert_eq!(failure.meta.requests, 1, "{:#}", failure.error);
        assert_eq!(failure.meta.served_304, 0);
        assert_eq!(failure.meta.quota.len(), 1, "{:?}", failure.meta.quota);
        assert_eq!(failure.meta.quota[0].remaining, 4321);

        // The envelope written for it carries that meta, plus `as_of`.
        let now = Utc::now();
        let info = ErrorInfo::from_error_at(&failure.error, now);
        assert_eq!(info.code, "not_found", "{info:?}");
        let envelope =
            serde_json::to_value(crate::render::error_envelope(now, failure.meta, info)).unwrap();
        assert_eq!(envelope["data"], serde_json::Value::Null);
        assert_eq!(envelope["error"]["code"], "not_found");
        assert_eq!(envelope["meta"]["requests"], 1, "{envelope}");
        assert_eq!(
            envelope["meta"]["quota"][0]["remaining"], 4321,
            "{envelope}"
        );
        assert!(envelope["meta"]["as_of"].is_string(), "{envelope}");
    }

    #[test]
    fn budget_exhausted_reports_the_requests_it_spent() {
        let fixture = Arc::new(FixtureTransport::new());
        // The issue has comments, so `issue show` needs a second request,
        // which the budget of 1 refuses before it is sent.
        fixture.expect_get(
            "/repos/o/r/issues/5",
            with_quota(ApiResponse::json(
                200,
                &json!({
                    "number": 5,
                    "title": "Crash",
                    "state": "open",
                    "labels": [],
                    "assignees": [],
                    "comments": 3,
                    "created_at": "2026-11-01T00:00:00Z",
                    "updated_at": "2026-11-20T00:00:00Z",
                    "user": {"login": "reporter"},
                    "body": "Steps.",
                    "html_url": "https://github.com/o/r/issues/5",
                }),
            )),
        );
        let cli = cli(
            "error-meta-budget",
            &["--max-requests", "1", "issue", "show", "o/r#5"],
        );
        let failure = failure(&cli, fixture.clone());
        fixture.assert_drained();
        assert_eq!(
            ErrorInfo::from_error(&failure.error).code,
            "budget_exhausted",
            "{:#}",
            failure.error
        );
        assert_eq!(failure.meta.requests, 1);
        assert_eq!(failure.meta.quota.len(), 1, "{:?}", failure.meta.quota);
    }

    /// An issue with three comments, as `GET /repos/o/r/issues/5` returns it.
    fn issue_five() -> serde_json::Value {
        json!({
            "number": 5,
            "title": "Crash",
            "state": "open",
            "labels": [],
            "assignees": [],
            "comments": 3,
            "created_at": "2026-11-01T00:00:00Z",
            "updated_at": "2026-11-20T00:00:00Z",
            "user": {"login": "reporter"},
            "body": "Steps.",
            "html_url": "https://github.com/o/r/issues/5",
        })
    }

    #[test]
    fn a_304_before_a_failure_is_counted() {
        let root = root("error-meta-304");
        // A first `issue show` caches the issue with its ETag.
        let fixture = Arc::new(FixtureTransport::new());
        fixture.expect_get(
            "/repos/o/r/issues/5",
            ApiResponse::json(200, &issue_five()).with_etag("\"five\""),
        );
        // Its comments, then its timeline.
        fixture.expect_any_get(ApiResponse::json(200, &json!([])));
        fixture.expect_any_get(ApiResponse::json(200, &json!([])));
        let report = run_with(
            &cli_at(&root, &["issue", "show", "o/r#5"]),
            Some(fixture.clone()),
        )
        .unwrap_or_else(|failure| panic!("{:#}", failure.error));
        fixture.assert_drained();
        assert_eq!(report.meta.requests, 3);

        // Revalidated with `--fresh`: the issue is unchanged (304), then its
        // comments page cannot be parsed, which fails the command.
        let fixture = Arc::new(FixtureTransport::new());
        fixture.expect_get(
            "/repos/o/r/issues/5",
            with_quota(ApiResponse::new(304, "").with_etag("\"five\"")),
        );
        fixture.expect_any_get(ApiResponse::new(200, "not json"));
        let cli = cli_at(&root, &["--fresh", "issue", "show", "o/r#5"]);
        let failure = failure(&cli, fixture.clone());
        fixture.assert_drained();
        assert!(
            format!("{:#}", failure.error).contains("comments of o/r#5"),
            "{:#}",
            failure.error
        );
        assert_eq!(failure.meta.requests, 2);
        assert_eq!(failure.meta.served_304, 1);
        assert_eq!(failure.meta.quota.len(), 1, "{:?}", failure.meta.quota);
    }

    #[test]
    fn a_failure_before_any_request_reports_none() {
        // No agent id: a usage error raised before the gateway is built.
        let cli = cli(
            "error-meta-usage",
            &[
                "issue",
                "mark",
                "o/r#1",
                "--verdict",
                "shortlist",
                "--note",
                "n",
            ],
        );
        let failure = failure(&cli, Arc::new(FixtureTransport::new()));
        assert_eq!(ErrorInfo::from_error(&failure.error).code, "usage");
        assert_eq!(failure.meta, Meta::default());
    }
}
