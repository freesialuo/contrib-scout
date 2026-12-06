//! Names of the things agents mark: repositories (`owner/repo`) and issues
//! (`owner/repo#123`). Keys are lowercased, because GitHub names are
//! case-insensitive and two agents must land on the same row.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Repo {
    pub owner: String,
    pub name: String,
}

impl Repo {
    /// Canonical key: `owner/repo`, lowercase.
    pub fn key(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

impl fmt::Display for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl From<Repo> for String {
    fn from(repo: Repo) -> Self {
        repo.key()
    }
}

impl TryFrom<String> for Repo {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Strips `https://github.com/` (or `github.com/`) and a trailing `.git` / `/`.
fn strip_url(input: &str) -> &str {
    let input = input.trim();
    let input = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("http://"))
        .unwrap_or(input);
    let input = input.strip_prefix("github.com/").unwrap_or(input);
    input.trim_end_matches('/')
}

impl FromStr for Repo {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let path = strip_url(input);
        let path = path.strip_suffix(".git").unwrap_or(path);
        let Some((owner, name)) = path.split_once('/') else {
            bail!("expected owner/repo, got {input:?}");
        };
        if !valid_segment(owner) || !valid_segment(name) {
            bail!("expected owner/repo, got {input:?}");
        }
        Ok(Self {
            owner: owner.to_ascii_lowercase(),
            name: name.to_ascii_lowercase(),
        })
    }
}

/// What a mark is attached to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    Repo(Repo),
    Issue(Repo, u64),
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo(repo) => write!(f, "{repo}"),
            Self::Issue(repo, number) => write!(f, "{repo}#{number}"),
        }
    }
}

impl FromStr for Target {
    type Err = anyhow::Error;

    /// `owner/repo`, `owner/repo#12`, or the github.com URL of either
    /// (`.../issues/12` and `.../pull/12` both name number 12).
    fn from_str(input: &str) -> Result<Self> {
        let path = strip_url(input);
        if let Some((repo, number)) = path.split_once('#') {
            return Ok(Self::Issue(repo.parse()?, parse_number(number, input)?));
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() == 4 && matches!(parts[2], "issues" | "pull") {
            let repo = format!("{}/{}", parts[0], parts[1]).parse()?;
            return Ok(Self::Issue(repo, parse_number(parts[3], input)?));
        }
        Ok(Self::Repo(path.parse()?))
    }
}

fn parse_number(text: &str, input: &str) -> Result<u64> {
    match text.parse::<u64>() {
        Ok(number) if number > 0 => Ok(number),
        _ => bail!("bad issue number in {input:?}"),
    }
}

/// The coarse verdict; the note and tags carry the precise reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Not worth anyone's time (no PRs accepted, AI PRs banned, issue taken,
    /// rejected, too large, ...). Hidden from later lists unless it changed.
    Skip,
    /// Worth working on: a recommended repository or a shortlisted issue.
    #[value(alias = "good")]
    Shortlist,
    /// Information only, no verdict (e.g. "AI PRs allowed, a human must
    /// review and own them"). Never hides anything.
    Info,
    /// An agent is reading it right now; others should pick something else.
    Wip,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Shortlist => "shortlist",
            Self::Info => "info",
            Self::Wip => "wip",
        }
    }

    /// Whether others should leave the item out of what they read next.
    pub fn hides(self) -> bool {
        matches!(self, Self::Skip | Self::Wip)
    }
}

impl FromStr for Status {
    type Err = anyhow::Error;
    fn from_str(input: &str) -> Result<Self> {
        match input {
            "skip" => Ok(Self::Skip),
            "shortlist" | "good" => Ok(Self::Shortlist),
            "info" => Ok(Self::Info),
            "wip" => Ok(Self::Wip),
            other => bail!("unknown status {other:?} (expected skip, shortlist, info or wip)"),
        }
    }
}

/// A free-form tag: lowercase, no spaces, at most 48 characters, e.g.
/// `ai:banned`, `ai:human-review-required`, `issue:assigned`.
pub fn normalize_tag(tag: &str) -> Result<String> {
    let tag = tag.trim().to_ascii_lowercase();
    if tag.is_empty()
        || tag.len() > 48
        || tag
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == ',')
    {
        bail!("bad tag {tag:?}: lowercase, no spaces or commas, at most 48 characters");
    }
    Ok(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        let repo: Target = "Cli/CLI".parse().unwrap();
        assert_eq!(repo.to_string(), "cli/cli");
        let issue: Target = "cli/cli#12".parse().unwrap();
        assert_eq!(issue.to_string(), "cli/cli#12");
        let url: Target = "https://github.com/cli/cli/issues/7".parse().unwrap();
        assert_eq!(url.to_string(), "cli/cli#7");
        let pr: Target = "github.com/cli/cli/pull/9/".parse().unwrap();
        assert_eq!(pr.to_string(), "cli/cli#9");
        let git: Target = "https://github.com/cli/cli.git".parse().unwrap();
        assert_eq!(git.to_string(), "cli/cli");
    }

    #[test]
    fn statuses_and_tags() {
        assert_eq!("good".parse::<Status>().unwrap(), Status::Shortlist);
        assert!(Status::Skip.hides() && Status::Wip.hides());
        assert!(!Status::Info.hides() && !Status::Shortlist.hides());
        assert_eq!(normalize_tag(" AI:Banned ").unwrap(), "ai:banned");
        assert!(
            normalize_tag("a b").is_err()
                && normalize_tag("").is_err()
                && normalize_tag("a,b").is_err()
        );
    }

    #[test]
    fn rejects_bad_targets() {
        for bad in [
            "cli", "cli/", "/cli", "a/b/c", "a/b#0", "a/b#x", "a b/c", "../x", "a/..",
        ] {
            assert!(bad.parse::<Target>().is_err(), "{bad} should not parse");
        }
    }
}
