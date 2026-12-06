//! Agent-written repository marks: `skip` (not worth considering) or `good`
//! (worth coming back to).
//!
//! A plain notebook entry, separate from the AI-policy marks: it says nothing
//! about whether a repository accepts AI contributions. `issue inbox`,
//! `candidates` and `discover` leave out the issues of `skip` repositories
//! (the last two unless `include_marked`), list issues of `good` ones first in
//! `candidates`, and `status` lists the `good` ones. Storage lives in
//! `store/repo_marks.rs` (table `repo_marks`, schema V4).

use crate::error::ScoutError;
use crate::models::{AgentId, ParseError, RepoName};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// The agent's verdict on a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoVerdict {
    /// Not worth considering; its issues are left out of later reads.
    Skip,
    /// Worth coming back to; its issues are listed first by `candidates`.
    Good,
}

impl RepoVerdict {
    pub const KNOWN: &'static [&'static str] = &["skip", "good"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Good => "good",
        }
    }
}

impl FromStr for RepoVerdict {
    type Err = ParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.trim().to_ascii_lowercase().as_str() {
            "skip" => Ok(Self::Skip),
            "good" => Ok(Self::Good),
            _ => Err(ParseError {
                what: "repository verdict",
                input: input.to_owned(),
                reason: format!("expected one of {}", Self::KNOWN.join(", ")),
            }),
        }
    }
}

impl fmt::Display for RepoVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One agent-written mark on a repository. At most one per repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMark {
    pub repo: RepoName,
    pub verdict: RepoVerdict,
    /// One sentence, shown verbatim.
    pub note: String,
    pub marked_by: AgentId,
    pub marked_at: DateTime<Utc>,
}

impl RepoMark {
    /// A new mark by `agent` at `now` (whole seconds, as stored), with the
    /// note trimmed and checked like an issue mark's note.
    pub fn new(
        repo: RepoName,
        verdict: RepoVerdict,
        note: &str,
        agent: &AgentId,
        now: DateTime<Utc>,
    ) -> Result<Self, ScoutError> {
        let mark = Self {
            repo,
            verdict,
            note: note.trim().to_owned(),
            marked_by: agent.clone(),
            marked_at: DateTime::from_timestamp(now.timestamp(), 0).unwrap_or(now),
        };
        mark.validate()?;
        Ok(mark)
    }

    /// Format checks only, on a mark being written.
    pub fn validate(&self) -> Result<(), ScoutError> {
        if self.note.trim().is_empty() {
            return Err(ScoutError::Usage("a repository mark needs a --note".into()));
        }
        if let Some(message) = crate::models::note_problem(&self.note) {
            return Err(ScoutError::Usage(message));
        }
        Ok(())
    }

    pub fn is_skip(&self) -> bool {
        self.verdict == RepoVerdict::Skip
    }

    pub fn is_good(&self) -> bool {
        self.verdict == RepoVerdict::Good
    }
}

/// The `meta.warnings` line for a stored repository mark left out because
/// this version cannot read it (`error` as returned by
/// [`Store::repo_marks`](crate::store::Store::repo_marks)).
pub fn unreadable_repo_mark(error: String) -> String {
    format!(
        "left an unreadable repository mark out (possibly written by a newer contrib-scout): {error}"
    )
}
