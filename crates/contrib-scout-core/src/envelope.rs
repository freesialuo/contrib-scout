//! Versioned JSON envelope (§10), shared by `--json`, `--ndjson`, and a future MCP layer.
//!
//! ```json
//! { "schema": "contrib-scout/v1",
//!   "meta": { "as_of", "requests", "served_304", "partial", "warnings", "quota", "reminders" },
//!   "data": ..., "page": {...}?, "error": {...}? }
//! ```
//! Every command that touches a repository fills `meta.reminders` (§5).

use crate::coordinator::QuotaSnapshot;
use crate::error::ScoutError;
use crate::models::{ParseError, Reminder};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = "contrib-scout/v1";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Meta {
    pub as_of: Option<DateTime<Utc>>,
    /// Network requests sent by this invocation (304s included).
    pub requests: u32,
    /// Requests answered `304 Not Modified`.
    pub served_304: u32,
    /// Some data could not be refreshed and came from the cache, or is missing.
    pub partial: bool,
    pub warnings: Vec<String>,
    /// Last observed shared quota per resource.
    pub quota: Vec<QuotaSnapshot>,
    pub reminders: Vec<Reminder>,
}

impl Meta {
    /// Adds a reminder unless an identical one is already present.
    pub fn remind(&mut self, reminder: Reminder) {
        if !self.reminders.contains(&reminder) {
            self.reminders.push(reminder);
        }
    }

    pub fn warn(&mut self, warning: impl Into<String>) {
        let warning = warning.into();
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub page: u32,
    pub limit: u32,
    pub total: u64,
}

/// Machine-readable error, present only when the command failed.
///
/// `details`, `retry_after_secs`, and `hint` are optional additions to the
/// original `{code, message, exit_code}`: omitted when absent, and older JSON
/// without them still deserializes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorInfo {
    /// [`ScoutError::code`], `usage` for parse errors, or `error`.
    pub code: String,
    pub message: String,
    pub exit_code: u8,
    /// Per-code structured fields ([`ScoutError::details`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    /// Seconds until a retry can succeed ([`ScoutError::retry_after`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// Fixed next step for this code ([`ScoutError::hint`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ErrorInfo {
    /// [`ErrorInfo::from_error_at`] as of the current time.
    pub fn from_error(error: &anyhow::Error) -> Self {
        Self::from_error_at(error, Utc::now())
    }

    /// Builds the error; `now` only feeds `retry_after_secs`.
    pub fn from_error_at(error: &anyhow::Error, now: DateTime<Utc>) -> Self {
        let message = format!("{error:#}");
        if let Some(scout) = ScoutError::find(error) {
            return Self {
                code: scout.code().into(),
                message,
                exit_code: scout.exit_code(),
                details: scout.details(),
                retry_after_secs: scout.retry_after(now),
                hint: Some(scout.hint().into()),
            };
        }
        if error.chain().any(|e| e.is::<ParseError>()) {
            return Self::plain("usage", message, 2);
        }
        Self::plain("error", message, 1)
    }

    /// The same error as reported by a live gate: the hint becomes
    /// [`ScoutError::gate_hint`] (never `--offline`); everything else stays.
    pub fn for_gate(mut self, error: &anyhow::Error) -> Self {
        if let Some(scout) = ScoutError::find(error) {
            self.hint = Some(scout.gate_hint().into());
        }
        self
    }

    fn plain(code: &str, message: String, exit_code: u8) -> Self {
        Self {
            code: code.into(),
            message,
            exit_code,
            details: None,
            retry_after_secs: None,
            hint: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub schema: String,
    pub meta: Meta,
    pub data: T,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<Page>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
}

impl<T> Envelope<T> {
    pub fn new(meta: Meta, data: T) -> Self {
        Self {
            schema: SCHEMA.into(),
            meta,
            data,
            page: None,
            error: None,
        }
    }
}

impl Envelope<serde_json::Value> {
    /// `data: null` plus `error`. `retry_after_secs` is measured from
    /// `meta.as_of` (or the current time when unset).
    pub fn failure(meta: Meta, error: &anyhow::Error) -> Self {
        let now = meta.as_of.unwrap_or_else(Utc::now);
        Self {
            error: Some(ErrorInfo::from_error_at(error, now)),
            ..Self::new(meta, serde_json::Value::Null)
        }
    }
}
