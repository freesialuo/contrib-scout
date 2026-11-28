//! `doctor [--live]`: setup checks (gh, auth, database, config, tracked sync
//! health, quota) reported as data, never as a failure.
//!
//! Without `--live` it sends zero network requests: `gh --version` is a local
//! process, everything else is read from disk. It never creates the database.
//! `--live` adds one authenticated `GET /user` through the normal gateway
//! (budget, shared quota, request log as usual). Exit code 1 when `problems`
//! is non-empty, with the normal success-shaped envelope.

use super::{quota, Context};
use crate::render::{Exit, Report};
use anyhow::Result;
use clap::Args;
use contrib_scout_core::config::{Config, TransportKind};
use contrib_scout_core::store::Store;
use contrib_scout_core::transport::gh::{Invocation, ProcessRunner, SystemRunner};
use contrib_scout_core::transport::ApiRequest;
use contrib_scout_core::ScoutError;
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Args, Debug)]
#[command(
    after_help = "data: {gh: {found, required, configured, path?, version?, error?}, auth: {checked, ok?, viewer?, detail?}, db: {path, exists, schema_version?, writable?, error?}, config: {path, exists, valid, error?}, tracked: {total, stale, never_synced}, quota: <as `quota`> | null, problems: [string]}.\nExit 0 when problems is empty, 1 otherwise. Without --live no network request is made and the database is not created."
)]
pub struct DoctorArgs {
    /// Also check authentication with one `GET /user` request (counts against budget and quota).
    #[arg(long)]
    pub live: bool,
}

/// Upper bound for `gh --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Default, Serialize)]
struct GhCheck {
    found: bool,
    /// gh is needed: the gh transport, or the HTTP transport without
    /// `GH_TOKEN` / `GITHUB_TOKEN` (it then asks `gh auth token`).
    required: bool,
    /// `gh_path` from the configuration.
    configured: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct AuthCheck {
    /// A live `GET /user` was sent (`--live`).
    checked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    /// The authenticated login.
    #[serde(skip_serializing_if = "Option::is_none")]
    viewer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct DbCheck {
    path: Option<PathBuf>,
    exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_version: Option<u32>,
    /// For a database not created yet: whether it can be created (probed).
    #[serde(skip_serializing_if = "Option::is_none")]
    writable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// A check that could not be completed (not a problem; also a warning).
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct ConfigCheck {
    path: Option<PathBuf>,
    exists: bool,
    valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct TrackedCheck {
    total: usize,
    /// Includes never-synced ones: a scheduled sync would refresh them.
    stale: usize,
    never_synced: usize,
}

#[derive(Debug, Serialize)]
struct Doctor {
    gh: GhCheck,
    auth: AuthCheck,
    db: DbCheck,
    config: ConfigCheck,
    tracked: TrackedCheck,
    quota: Value,
    problems: Vec<String>,
}

pub fn run(ctx: &mut Context<'_>, args: &DoctorArgs) -> Result<Report> {
    let mut problems = Vec::new();
    let (config_check, config) = check_config(ctx);
    if let Some(error) = &config_check.error {
        problems.push(format!("config file is invalid: {error}"));
    }
    let config = config.unwrap_or_default();

    let gh = check_gh(&config);
    if gh.required && !gh.found {
        problems.push(format!(
            "gh executable not found ({:?}): install the GitHub CLI or set gh_path",
            gh.configured
        ));
    } else if gh.required && gh.version.is_none() {
        problems.push(format!(
            "gh --version failed: {}",
            gh.error.as_deref().unwrap_or("no output")
        ));
    }

    // Before the database check: `--live` builds the gateway, which opens
    // (and if needed creates) the database like every networked command.
    let mut requests = (0, 0);
    let auth = if args.live {
        live_auth(ctx, &config_check, &gh, &mut requests)
    } else {
        AuthCheck::default()
    };
    // `commands::run` fills `meta.quota` for commands that built `Services`
    // and fails the command if that read fails. Doctor reads the quota itself
    // below and reports a failure as a problem, so opt out: a damaged quota
    // table must never replace this report with an error envelope.
    ctx.services_store.take();
    if auth.checked && auth.ok != Some(true) {
        problems.push(format!(
            "GitHub authentication check failed: {}",
            auth.detail.as_deref().unwrap_or("unknown error")
        ));
    }

    let (db, store) = check_db(ctx);
    if let Some(error) = &db.error {
        problems.push(format!("database: {error}"));
    }
    if db.writable == Some(false) && db.error.is_none() {
        problems.push("database is not writable".into());
    }

    let mut tracked = TrackedCheck::default();
    let mut quota_data = Value::Null;
    let mut quota_snapshots = Vec::new();
    if let Some(store) = &store {
        match store.tracked_status(ctx.now, config.ttls().issue_index) {
            Ok(status) => {
                tracked.total = status.len();
                tracked.stale = status.iter().filter(|s| s.stale).count();
                tracked.never_synced = status.iter().filter(|s| s.never_synced()).count();
            }
            Err(error) => problems.push(format!("cannot read tracked repositories: {error:#}")),
        }
        if config_check.valid {
            match quota::run(ctx) {
                Ok(report) => {
                    quota_data = report.data;
                    quota_snapshots = report.meta.quota;
                }
                Err(error) => problems.push(format!("cannot read quota: {error:#}")),
            }
        }
    }

    let doctor_db_detail = db.detail.clone();
    let doctor = Doctor {
        gh,
        auth,
        db,
        config: config_check,
        tracked,
        quota: quota_data,
        problems,
    };
    let human = human_lines(&doctor, &quota_snapshots);
    let exit = if doctor.problems.is_empty() {
        Exit::Ok
    } else {
        Exit::Problems
    };
    let mut report = Report::new(serde_json::to_value(&doctor)?).human(human);
    report.exit = exit;
    report.meta.quota = quota_snapshots;
    report.meta.requests = requests.0;
    report.meta.served_304 = requests.1;
    if let Some(detail) = &doctor_db_detail {
        report.meta.warn(detail.clone());
    }
    Ok(report)
}

fn check_config(ctx: &Context<'_>) -> (ConfigCheck, Option<Config>) {
    let file = match ctx.config_file() {
        Ok(file) => file,
        Err(error) => {
            let check = ConfigCheck {
                error: Some(format!("{error:#}")),
                ..ConfigCheck::default()
            };
            return (check, None);
        }
    };
    let mut check = ConfigCheck {
        path: Some(file.path().to_owned()),
        exists: file.path().is_file(),
        ..ConfigCheck::default()
    };
    match file.load() {
        Ok(config) => {
            check.valid = true;
            (check, Some(config))
        }
        Err(error) => {
            check.error = Some(format!("{error:#}"));
            (check, None)
        }
    }
}

fn check_gh(config: &Config) -> GhCheck {
    let token_in_env = ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .any(|key| std::env::var(key).is_ok_and(|v| !v.trim().is_empty()));
    let mut check = GhCheck {
        required: config.transport == TransportKind::Gh || !token_in_env,
        configured: config.gh_path.clone(),
        path: locate(&config.gh_path),
        ..GhCheck::default()
    };
    let invocation = Invocation {
        program: PathBuf::from(&config.gh_path),
        args: vec!["--version".into()],
        env: vec![("GH_PROMPT_DISABLED".into(), "1".into())],
        env_remove: Vec::new(),
        stdin: None,
        timeout: VERSION_TIMEOUT,
    };
    match SystemRunner.run(&invocation) {
        Ok(output) => {
            check.found = true;
            let text = String::from_utf8_lossy(&output.stdout);
            let first = text.lines().map(str::trim).find(|l| !l.is_empty());
            if output.success() && first.is_some() {
                check.version = first.map(str::to_owned);
            } else {
                check.error = Some(match output.exit_code {
                    Some(code) => format!("gh --version exited with code {code}"),
                    None => "gh --version was terminated".into(),
                });
            }
        }
        // Started but hung (or another start failure for a file that is
        // there): it exists, it just does not work.
        Err(error) if error.kind() != std::io::ErrorKind::NotFound && check.path.is_some() => {
            check.found = true;
            check.error = Some(match error.kind() {
                std::io::ErrorKind::TimedOut => format!("gh --version {error}"),
                _ => format!("cannot run gh: {error}"),
            });
        }
        Err(error) => {
            check.path = None;
            check.error = Some(error.to_string());
        }
    }
    check
}

/// The executable `Command::new(program)` would start, if it can be found:
/// `program` itself when it names a path, else the first match on `PATH`.
fn locate(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() || path.components().count() > 1 {
        return with_extensions(path).into_iter().find(|p| p.is_file());
    }
    let dirs = std::env::var_os("PATH")?;
    std::env::split_paths(&dirs)
        .flat_map(|dir| with_extensions(&dir.join(program)))
        .find(|p| p.is_file())
}

/// On Windows a name without an extension also resolves to `name.exe`.
fn with_extensions(path: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![path.to_owned()];
    if cfg!(windows) && path.extension().is_none() {
        candidates.insert(0, path.with_extension("exe"));
    }
    candidates
}

fn live_auth(
    ctx: &Context<'_>,
    config: &ConfigCheck,
    gh: &GhCheck,
    requests: &mut (u32, u32),
) -> AuthCheck {
    let skipped = |why: &str| AuthCheck {
        detail: Some(format!("skipped: {why}")),
        ..AuthCheck::default()
    };
    if ctx.cli.offline {
        return skipped("--offline forbids the live check");
    }
    if !config.valid {
        return skipped("the configuration file is invalid");
    }
    if gh.required && !gh.found {
        return skipped("the gh executable was not found");
    }
    let mut auth = AuthCheck {
        checked: true,
        ok: Some(false),
        ..AuthCheck::default()
    };
    let services = match ctx.services() {
        Ok(services) => services,
        Err(error) => {
            auth.detail = Some(format!("{error:#}"));
            return auth;
        }
    };
    let result = services.gateway.send(&ApiRequest::get("/user"));
    let metrics = services.gateway.metrics();
    *requests = (metrics.requests, metrics.served_304);
    match result {
        Ok(response) if response.is_success() => {
            let login = response
                .json_body::<Value>()
                .ok()
                .and_then(|body| body.get("login").and_then(Value::as_str).map(str::to_owned));
            match login {
                Some(login) => {
                    auth.ok = Some(true);
                    auth.viewer = Some(login);
                }
                None => auth.detail = Some("GET /user returned no login".into()),
            }
        }
        Ok(response) => {
            auth.detail = Some(format!("GET /user returned HTTP {}", response.status));
        }
        Err(error) => {
            auth.detail = Some(match ScoutError::find(&error) {
                Some(ScoutError::HttpStatus { status: 401, .. }) => {
                    "not authenticated (HTTP 401); ask the user to run `gh auth login`".into()
                }
                _ => format!("{error:#}"),
            });
        }
    }
    auth
}

/// Opens the database only if it already exists; never creates it.
fn check_db(ctx: &Context<'_>) -> (DbCheck, Option<Store>) {
    let path = match ctx.db_path() {
        Ok(path) => path,
        Err(error) => {
            let check = DbCheck {
                error: Some(format!("{error:#}")),
                ..DbCheck::default()
            };
            return (check, None);
        }
    };
    let mut check = DbCheck {
        exists: path.is_file(),
        path: Some(path.clone()),
        ..DbCheck::default()
    };
    if !check.exists {
        if path.exists() {
            check.writable = Some(false);
            check.error = Some(format!("{} exists but is not a file", path.display()));
        } else {
            probe_creatable(&path, &mut check);
        }
        return (check, None);
    }
    // Before `Store::open`, so our own connection cannot be the one in the way.
    let writable = match write_access(&path) {
        Access::Allowed => Some(true),
        Access::Denied(error) => {
            check.error = Some(format!("{} is not writable: {error}", path.display()));
            Some(false)
        }
        Access::Unverified(error) => {
            check.detail = Some(format!(
                "could not verify that {} is writable: {error}",
                path.display()
            ));
            None
        }
    };
    let read_only = writable == Some(false);
    match Store::open(&path) {
        Ok(store) => {
            check.writable = writable;
            match store.schema_version() {
                Ok(version) => check.schema_version = Some(version),
                Err(error) => check.error = Some(format!("{error:#}")),
            }
            (check, Some(store))
        }
        Err(error) => {
            check.writable = read_only.then_some(false);
            let open = format!("cannot open {}: {error:#}", path.display());
            check.error = Some(match check.error.take() {
                Some(denied) => format!("{denied}; {open}"),
                None => open,
            });
            (check, None)
        }
    }
}

/// The outcome of an effective access check.
#[derive(Debug, PartialEq, Eq)]
enum Access {
    Allowed,
    /// A real access failure: a problem.
    Denied(String),
    /// Something else got in the way (e.g. a Windows sharing violation): unknown.
    Unverified(String),
}

/// Effective write access to an existing file: opens it for writing without
/// creating or truncating it, writes nothing, and closes it at once. Unlike
/// the permission bits, this answers for this process (root,
/// `CAP_DAC_OVERRIDE`, ACLs). SQLite opens its files with read and write
/// sharing, so another connection does not block this open; if something
/// does (`ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION`), it is
/// unverified, not denied.
fn write_access(path: &Path) -> Access {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => {
            drop(file);
            Access::Allowed
        }
        Err(error) => classify_access_error(&error),
    }
}

fn classify_access_error(error: &std::io::Error) -> Access {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let sharing = cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        );
    if sharing {
        return Access::Unverified(error.to_string());
    }
    match error.kind() {
        std::io::ErrorKind::PermissionDenied
        | std::io::ErrorKind::ReadOnlyFilesystem
        | std::io::ErrorKind::NotADirectory => Access::Denied(error.to_string()),
        _ => Access::Unverified(error.to_string()),
    }
}

/// A unique name for a probe entry in `dir`.
fn probe_path(dir: &Path, suffix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    dir.join(format!(
        ".contrib-scout-doctor-{}-{nanos}.{suffix}",
        std::process::id()
    ))
}

/// Creates and removes a probe file in `dir`. `Err` is the creation failure;
/// a failed removal is returned in `Ok(Some(note))`.
fn probe_file(dir: &Path) -> std::io::Result<Option<String>> {
    let probe = probe_path(dir, "probe");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    drop(file);
    Ok(std::fs::remove_file(&probe).err().map(|error| {
        format!(
            "could not remove the probe file {}: {error}",
            probe.display()
        )
    }))
}

/// Creates a probe directory in `dir` (as `create_dir_all` would), a file
/// inside it (as `Store::open` would), and removes both.
fn probe_dir(dir: &Path) -> std::io::Result<Option<String>> {
    let probe = probe_path(dir, "probedir");
    std::fs::create_dir(&probe)?;
    let inner = probe_file(&probe);
    let removed = std::fs::remove_dir(&probe).err().map(|error| {
        format!(
            "could not remove the probe directory {}: {error}",
            probe.display()
        )
    });
    match inner {
        Ok(note) => Ok(note.or(removed)),
        Err(error) => {
            // Report the creation failure; a leftover directory as well.
            if let Some(removed) = removed {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("{error}; {removed}"),
                ));
            }
            Err(error)
        }
    }
}

/// For a database that does not exist yet: can it be created? `Store::open`
/// creates the missing directories under the nearest existing ancestor and
/// then the file, so that ancestor must be a directory we can create entries
/// in. Directory permission attributes are unreliable (Windows ignores the
/// read-only bit), so this probes what will actually happen there: when
/// parent directories are missing, it creates and removes a uniquely named
/// temporary subdirectory (with a file inside); otherwise a uniquely named
/// file. The real directories and the database are never created, and
/// nothing is left behind (a failed cleanup is noted in `detail`). Sets
/// `writable`, and `error` (a problem) or `detail` (could not verify).
fn probe_creatable(path: &Path, check: &mut DbCheck) {
    // A bare file name has the empty path as parent: the current directory.
    let ancestor = path
        .ancestors()
        .skip(1)
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .find(|p| p.exists());
    let Some(ancestor) = ancestor else {
        check.writable = Some(false);
        check.error = Some(format!(
            "cannot create the database: no parent directory of {} exists",
            path.display()
        ));
        return;
    };
    if !ancestor.is_dir() {
        check.writable = Some(false);
        check.error = Some(format!(
            "cannot create the database: {} is not a directory",
            ancestor.display()
        ));
        return;
    }
    // Missing parents: `create_dir_all` must add a directory here first, which
    // an ACL can deny while still allowing files.
    let parent_missing = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_some_and(|p| p != ancestor);
    let probed = if parent_missing {
        probe_dir(ancestor)
    } else {
        probe_file(ancestor)
    };
    match probed {
        Ok(note) => {
            check.writable = Some(true);
            check.detail = note;
        }
        Err(error) => match classify_access_error(&error) {
            Access::Denied(error) => {
                check.writable = Some(false);
                check.error = Some(format!(
                    "cannot create the database under {}: {error}",
                    ancestor.display()
                ));
            }
            Access::Allowed | Access::Unverified(_) => {
                check.detail = Some(format!(
                    "could not verify that the database can be created under {}: {error}",
                    ancestor.display()
                ));
            }
        },
    }
}

fn line(ok: Option<bool>, name: &str, text: impl AsRef<str>) -> String {
    let tag = match ok {
        Some(true) => "[ok]",
        Some(false) => "[FAIL]",
        None => "[--]",
    };
    format!("{tag:<6} {name}: {}", text.as_ref())
}

fn display(path: Option<&PathBuf>) -> String {
    path.map_or_else(|| "-".into(), |p| p.display().to_string())
}

fn human_lines(
    doctor: &Doctor,
    quota: &[contrib_scout_core::coordinator::QuotaSnapshot],
) -> Vec<String> {
    let mut lines = Vec::new();
    let gh = &doctor.gh;
    lines.push(match (&gh.version, gh.found) {
        (Some(version), _) => line(
            Some(true),
            "gh",
            format!(
                "{version} ({})",
                gh.path
                    .as_ref()
                    .map_or_else(|| gh.configured.clone(), |p| p.display().to_string())
            ),
        ),
        (None, _) if !gh.required => line(
            None,
            "gh",
            "not usable, not needed (http transport with a token in the environment)",
        ),
        (None, true) => line(
            Some(false),
            "gh",
            gh.error.as_deref().unwrap_or("gh --version failed"),
        ),
        (None, false) => line(
            Some(false),
            "gh",
            format!(
                "not found ({:?}); install the GitHub CLI or set gh_path",
                gh.configured
            ),
        ),
    });

    let config = &doctor.config;
    lines.push(match (&config.error, config.exists) {
        (Some(error), _) => line(
            Some(false),
            "config",
            format!("{}: {error}", display(config.path.as_ref())),
        ),
        (None, true) => line(Some(true), "config", display(config.path.as_ref())),
        (None, false) => line(
            Some(true),
            "config",
            format!("{} (not present; defaults)", display(config.path.as_ref())),
        ),
    });

    let db = &doctor.db;
    let db_path = display(db.path.as_ref());
    lines.push(match (&db.error, db.exists, db.writable) {
        (Some(error), _, _) => line(Some(false), "database", format!("{db_path}: {error}")),
        (None, true, Some(false)) => {
            line(Some(false), "database", format!("{db_path} (not writable)"))
        }
        (None, true, _) => line(
            Some(true),
            "database",
            format!(
                "{db_path} (schema {})",
                db.schema_version.map_or("-".into(), |v| v.to_string())
            ),
        ),
        (None, false, _) => line(
            None,
            "database",
            match &db.detail {
                Some(detail) => format!("{db_path} (not created yet; {detail})"),
                None => format!("{db_path} (not created yet; created on first use)"),
            },
        ),
    });

    let auth = &doctor.auth;
    lines.push(match (auth.checked, auth.ok, &auth.viewer) {
        (true, Some(true), Some(viewer)) => {
            line(Some(true), "auth", format!("authenticated as {viewer}"))
        }
        (true, _, _) => line(
            Some(false),
            "auth",
            auth.detail
                .as_deref()
                .unwrap_or("authentication check failed"),
        ),
        (false, _, _) => line(
            None,
            "auth",
            auth.detail
                .as_deref()
                .unwrap_or("not checked (run `contrib-scout doctor --live`)"),
        ),
    });

    let tracked = &doctor.tracked;
    lines.push(line(
        Some(true),
        "tracked",
        format!(
            "{} tracked, {} stale, {} never synced",
            tracked.total, tracked.stale, tracked.never_synced
        ),
    ));

    lines.push(if doctor.quota.is_null() {
        line(None, "quota", "not read")
    } else if quota.is_empty() {
        line(Some(true), "quota", "no quota observed yet")
    } else {
        line(
            Some(true),
            "quota",
            quota
                .iter()
                .map(|s| format!("{} {}/{}", s.resource.as_str(), s.remaining, s.limit))
                .collect::<Vec<_>>()
                .join(", "),
        )
    });

    lines.push(String::new());
    match doctor.problems.len() {
        0 => lines.push("No problems found.".into()),
        n => {
            lines.push(format!("{n} problem{}:", if n == 1 { "" } else { "s" }));
            lines.extend(doctor.problems.iter().map(|p| format!("  - {p}")));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn access_errors_are_denied_only_for_real_access_failures() {
        assert!(matches!(
            classify_access_error(&Error::from(ErrorKind::PermissionDenied)),
            Access::Denied(_)
        ));
        assert!(matches!(
            classify_access_error(&Error::from(ErrorKind::ReadOnlyFilesystem)),
            Access::Denied(_)
        ));
        assert!(matches!(
            classify_access_error(&Error::from(ErrorKind::Interrupted)),
            Access::Unverified(_)
        ));
        assert!(matches!(
            classify_access_error(&Error::other("odd")),
            Access::Unverified(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_violations_are_unverified_not_denied() {
        for code in [32, 33] {
            assert!(
                matches!(
                    classify_access_error(&Error::from_raw_os_error(code)),
                    Access::Unverified(_)
                ),
                "os error {code}"
            );
        }
        // ERROR_ACCESS_DENIED stays a real denial.
        assert!(matches!(
            classify_access_error(&Error::from_raw_os_error(5)),
            Access::Denied(_)
        ));
    }

    #[test]
    fn write_access_neither_creates_nor_truncates() {
        let dir = std::env::temp_dir().join(format!(
            "contrib-scout-doctor-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.db");
        assert!(matches!(write_access(&missing), Access::Unverified(_)));
        assert!(!missing.exists(), "must not create");
        let existing = dir.join("existing.db");
        std::fs::write(&existing, b"data").unwrap();
        assert_eq!(write_access(&existing), Access::Allowed);
        assert_eq!(
            std::fs::read(&existing).unwrap(),
            b"data",
            "must not truncate"
        );
        std::fs::remove_file(&existing).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn directory_probe_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!(
            "contrib-scout-doctor-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(probe_dir(&dir).unwrap(), None);
        assert_eq!(probe_file(&dir).unwrap(), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir(&dir).unwrap();
    }
}
