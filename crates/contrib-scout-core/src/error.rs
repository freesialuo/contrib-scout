//! Typed errors that callers must be able to tell apart.
//!
//! Functions return [`anyhow::Result`]; a [`ScoutError`] anywhere in the error
//! chain decides the machine-readable `error.code` and the exit code (§10:
//! `1` error, `2` usage). Use [`ScoutError::find`] to look it up.

use crate::coordinator::Resource;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use std::borrow::Cow;
use std::fmt;

pub type Result<T, E = anyhow::Error> = std::result::Result<T, E>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScoutError {
    /// A command or service that a later delivery step will implement (§12).
    NotImplemented { feature: &'static str },
    /// Invalid arguments or values supplied by the caller. Exit code 2.
    Usage(String),
    /// A request refused on what was read, not on its arguments (`policy
    /// confirm` when the policy changed or its evidence cannot be re-read).
    /// Reported as `usage` (exit 2) like before, but with its own next step,
    /// since fixing the arguments cannot help.
    Refused { message: String, hint: &'static str },
    /// The per-invocation request budget (`--max-requests`) is spent.
    BudgetExhausted { limit: u32 },
    /// Shared quota is at or below its reserve threshold (§9, default core 500, search 5).
    QuotaReserved {
        resource: Resource,
        remaining: u32,
        reserve: u32,
        reset_at: Option<DateTime<Utc>>,
    },
    /// The global, all-agent request window (per minute / per hour) is full (§9).
    WindowLimit {
        /// The one resource the window counts, or `None` for the per-minute
        /// and per-hour windows, which count requests of every resource.
        scope: Option<Resource>,
        window: &'static str,
        limit: u32,
        /// Requests already in the window when the reservation was refused.
        used: u32,
    },
    /// A live read was required but the mode forbids the network (e.g. `--offline` on a gate, §4).
    LiveRequired { what: String },
    /// The network or `gh` could not be reached. Gates fail closed on this (§8).
    NetworkUnavailable { message: String },
    /// GitHub answered with a non-retryable status, or a retryable one the
    /// gateway gave up on (attempts spent, or a server pause beyond
    /// `max_retry_wait`).
    HttpStatus {
        status: u16,
        url: String,
        /// When the server-requested pause ends: from `Retry-After`,
        /// `x-ratelimit-reset`, the one-minute pause after a header-less rate
        /// limit, or a pause another agent shared. Set only when the gateway
        /// recorded such a pause, and the later one when several apply;
        /// `None` otherwise (never guessed). A 403 with it was rate limited.
        /// One without it is treated as a refusal, which it normally is: the
        /// exceptions are a gateway built with `honor_retry_after: false` and
        /// a server deadline too far out to represent.
        retry_at: Option<DateTime<Utc>>,
    },
    /// A requested local record does not exist.
    NotFound { what: String },
    /// Some input records are invalid (`issue mark --from`). A usage error
    /// (code `usage`, exit 2) whose `details.lines` lists each `{line, error}`.
    InvalidLines {
        message: String,
        lines: Vec<LineError>,
    },
    /// The configuration file cannot be used: it is not valid TOML, has an
    /// unknown key, or has an invalid value. Every command that reads the
    /// configuration fails with it until the file is fixed.
    ConfigInvalid {
        path: String,
        /// The offending key; `None` when the file is not valid TOML.
        key: Option<String>,
        reason: String,
    },
}

/// One invalid input record of [`ScoutError::InvalidLines`]: its 1-based line
/// number and why it was rejected.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LineError {
    pub line: usize,
    pub error: String,
}

impl ScoutError {
    /// Stable snake_case identifier written to `error.code` in JSON output.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotImplemented { .. } => "not_implemented",
            Self::Usage(_) | Self::Refused { .. } | Self::InvalidLines { .. } => "usage",
            Self::BudgetExhausted { .. } => "budget_exhausted",
            Self::QuotaReserved { .. } => "quota_reserved",
            Self::WindowLimit { .. } => "window_limit",
            Self::LiveRequired { .. } => "live_required",
            Self::NetworkUnavailable { .. } => "network_unavailable",
            Self::HttpStatus { .. } => "http_status",
            Self::NotFound { .. } => "not_found",
            Self::ConfigInvalid { .. } => "config_invalid",
        }
    }

    /// Process exit code (§10): `2` for usage errors, `1` for everything else.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) | Self::Refused { .. } | Self::InvalidLines { .. } => 2,
            _ => 1,
        }
    }

    /// Structured fields for `error.details`, keyed as on the variant. `None`
    /// when the variant carries nothing beyond its message (`usage`,
    /// `network_unavailable`).
    pub fn details(&self) -> Option<serde_json::Value> {
        let details = match self {
            Self::NotImplemented { feature } => json!({ "feature": feature }),
            Self::Usage(_) | Self::Refused { .. } | Self::NetworkUnavailable { .. } => return None,
            Self::BudgetExhausted { limit } => json!({ "limit": limit }),
            Self::QuotaReserved {
                resource,
                remaining,
                reserve,
                reset_at,
            } => json!({
                "resource": resource,
                "remaining": remaining,
                "reserve": reserve,
                "reset_at": reset_at,
            }),
            // `resource` predates `scope` and is kept for older readers: it
            // is `all` for the windows that count every resource.
            Self::WindowLimit {
                scope,
                window,
                limit,
                used,
            } => json!({
                "resource": scope.map_or("all", Resource::as_str),
                "scope": scope.map_or("all_resources", Resource::as_str),
                "window": window,
                "limit": limit,
                "used": used,
            }),
            Self::LiveRequired { what } | Self::NotFound { what } => json!({ "what": what }),
            Self::InvalidLines { lines, .. } => json!({ "lines": lines }),
            Self::HttpStatus {
                status,
                url,
                retry_at,
            } => json!({ "status": status, "url": url, "retry_at": retry_at }),
            Self::ConfigInvalid { path, key, .. } => json!({ "path": path, "key": key }),
        };
        Some(details)
    }

    /// Seconds to wait before a retry can succeed, as of `now`: the time to a
    /// quota reset or to the end of a server-requested pause (rounded up, `0`
    /// once it has passed), or the window length as an upper bound for a full
    /// window. `None` when waiting will not help or the wait is unknown.
    pub fn retry_after(&self, now: DateTime<Utc>) -> Option<u64> {
        match self {
            Self::QuotaReserved {
                reset_at: Some(at), ..
            }
            | Self::HttpStatus {
                retry_at: Some(at), ..
            } => {
                let wait = *at - now;
                if wait <= TimeDelta::zero() {
                    return Some(0);
                }
                // Positive: whole seconds, plus one for any remainder, so a
                // deadline even a nanosecond away never reads as 0.
                let secs = u64::try_from(wait.num_seconds()).unwrap_or(u64::MAX);
                Some(secs.saturating_add(u64::from(wait.subsec_nanos() > 0)))
            }
            Self::WindowLimit { window, .. } => match *window {
                "minute" => Some(60),
                "hour" => Some(3600),
                _ => None,
            },
            _ => None,
        }
    }

    /// A code-specific next step for agents and humans: fixed per code, except
    /// that `config_invalid` names the file and the key to fix.
    pub fn hint(&self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::ConfigInvalid { path, key, .. } => {
                let what = match key {
                    Some(key) => format!("fix or remove the key `{key}`"),
                    None => "make it valid TOML".to_owned(),
                };
                return Cow::Owned(format!(
                    "edit {path}: {what} (or point --config / CONTRIB_SCOUT_CONFIG at another file); every command that reads the configuration fails the same way until then"
                ));
            }
            Self::NotImplemented { .. } => {
                "this command is not available in this version; do not retry"
            }
            Self::Usage(_) | Self::InvalidLines { .. } => {
                "fix the arguments (see --help); retrying unchanged fails the same way"
            }
            Self::Refused { hint, .. } => *hint,
            Self::BudgetExhausted { .. } => {
                "continue from cache with --offline (gates still need live data), or rerun once with a higher --max-requests; do not raise it repeatedly"
            }
            Self::QuotaReserved { .. } => {
                "shared quota is reserved for other agents; wait retry_after_secs or continue from cache with --offline (gates still need live data)"
            }
            Self::WindowLimit { .. } => {
                "the shared request window is full; wait up to retry_after_secs or continue from cache with --offline (gates still need live data)"
            }
            Self::LiveRequired { .. } => {
                "remove --offline; this needs live GitHub data and fails closed without it"
            }
            Self::NetworkUnavailable { .. } => {
                "run `contrib-scout doctor` to check that gh is installed and authenticated, then retry later; gates fail closed until GitHub is reachable"
            }
            Self::HttpStatus {
                status: 500..=599,
                retry_at: Some(_),
                ..
            } => "GitHub is failing (server error) and asked for a pause; wait retry_after_secs before one retry",
            Self::HttpStatus {
                status: 500..=599,
                ..
            } => "GitHub is failing (server error); retry later",
            Self::HttpStatus {
                status: 429 | 403,
                retry_at: Some(_),
                ..
            } => {
                "rate limited by GitHub (a pause shared by all agents); wait retry_after_secs before one retry, or continue from cache with --offline (gates still need live data)"
            }
            Self::HttpStatus { status: 429, .. } => {
                "rate limited by GitHub (a pause shared by all agents); wait several minutes before one retry"
            }
            Self::HttpStatus { .. } => {
                "GitHub refused the request; check the reference and your access, since retrying unchanged fails the same way"
            }
            Self::NotFound { .. } => {
                "check the reference; for data missing from the cache, run the live command (without --offline) first; for a missing claim or mark, create it first (gate start, policy set)"
            }
        })
    }

    /// [`ScoutError::hint`] for a failed live gate (`gate start` / `gate pr`).
    /// Gates refuse `--offline` and never use the cache, so the hints that
    /// offer it (budget, quota, window, a rate limit with a known pause) say
    /// to wait and retry the gate instead; every other hint is unchanged.
    pub fn gate_hint(&self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::BudgetExhausted { .. } => {
                "rerun the gate once with a higher --max-requests; do not raise it repeatedly (gates need live data and never use the cache)"
            }
            Self::QuotaReserved { .. } => {
                "shared quota is reserved for other agents; wait retry_after_secs, then retry the gate once (gates need live data and never use the cache)"
            }
            Self::WindowLimit { .. } => {
                "the shared request window is full; wait up to retry_after_secs, then retry the gate once (gates need live data and never use the cache)"
            }
            Self::HttpStatus {
                status: 429 | 403,
                retry_at: Some(_),
                ..
            } => {
                "rate limited by GitHub (a pause shared by all agents); wait retry_after_secs, then retry the gate once (gates need live data and never use the cache)"
            }
            _ => return self.hint(),
        })
    }

    /// The first `ScoutError` in an error chain, if any.
    pub fn find(error: &anyhow::Error) -> Option<&ScoutError> {
        error.chain().find_map(|e| e.downcast_ref::<ScoutError>())
    }
}

impl fmt::Display for ScoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotImplemented { feature } => write!(f, "{feature} is not implemented yet"),
            Self::Usage(message)
            | Self::Refused { message, .. }
            | Self::InvalidLines { message, .. } => f.write_str(message),
            Self::BudgetExhausted { limit } => {
                write!(f, "request budget exhausted ({limit} requests)")
            }
            Self::QuotaReserved {
                resource,
                remaining,
                reserve,
                reset_at,
            } => {
                write!(
                    f,
                    "{resource} quota has {remaining} requests left, at or below the reserve of {reserve}"
                )?;
                if let Some(reset) = reset_at {
                    write!(f, "; resets at {}", reset.to_rfc3339())?;
                }
                Ok(())
            }
            Self::WindowLimit {
                scope,
                window,
                limit,
                used,
            } => match scope {
                None => write!(
                    f,
                    "shared request window limit reached: {used} of {limit} requests per {window}, counted across all resources and agents"
                ),
                Some(resource) => write!(
                    f,
                    "shared {resource} window limit reached: {used} of {limit} {resource} requests per {window}, counted across all agents"
                ),
            },
            Self::LiveRequired { what } => {
                write!(f, "{what} requires live GitHub data; remove --offline")
            }
            Self::NetworkUnavailable { message } => write!(f, "network unavailable: {message}"),
            Self::HttpStatus {
                status,
                url,
                retry_at,
            } => {
                write!(f, "{url} returned HTTP {status}")?;
                if let Some(at) = retry_at {
                    write!(f, "; retry after {}", at.to_rfc3339())?;
                }
                Ok(())
            }
            Self::NotFound { what } => write!(f, "{what} not found"),
            Self::ConfigInvalid { path, reason, .. } => {
                write!(f, "invalid config file {path}: {reason}")
            }
        }
    }
}

impl std::error::Error for ScoutError {}

/// Shorthand for the error every step-1 stub returns.
pub fn not_implemented(feature: &'static str) -> anyhow::Error {
    ScoutError::NotImplemented { feature }.into()
}
