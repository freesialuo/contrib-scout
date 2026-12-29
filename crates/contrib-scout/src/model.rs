//! Names of the things agents mark: repositories (`owner/repo`) and issues
//! (`owner/repo#123`). Keys are lowercased, because GitHub names are
//! case-insensitive and two agents must land on the same row.

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `text` without `prefix`, compared ignoring ASCII case.
fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// Strip URL syntax once. In a bare key, even `github.com` can be an
/// owner, and `.git` is part of the repository name.
fn strip_url(input: &str) -> &str {
    let input = input.trim();
    let host = strip_prefix_ci(input, "https://")
        .or_else(|| strip_prefix_ci(input, "http://"))
        .unwrap_or(input);
    let host = strip_prefix_ci(host, "www.").unwrap_or(host);
    let Some(path) = strip_prefix_ci(host, "github.com/") else {
        return input.trim_end_matches('/');
    };
    let (base, rest) = path.split_at(path.find(['?', '#']).unwrap_or(path.len()));
    let base = base.trim_end_matches('/');
    // A numeric fragment on a repository is the owner/repo#12 shorthand.
    let issue = rest
        .strip_prefix('#')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    match base.matches('/').count() {
        0 => input.trim_end_matches('/'),
        1 if issue => path,
        1 => base.strip_suffix(".git").unwrap_or(base),
        _ => base,
    }
}

impl FromStr for Repo {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        Self::from_path(strip_url(input), input)
    }
}

impl Repo {
    fn from_path(path: &str, input: &str) -> Result<Self> {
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

/// A SQLite integer greater than zero. Zero names the repository itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IssueNumber(i64);

impl IssueNumber {
    pub fn new(number: i64) -> Option<Self> {
        (number > 0).then_some(Self(number))
    }

    pub fn get(self) -> i64 {
        self.0
    }
}

/// What a mark is attached to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Repo(Repo),
    Issue(Repo, IssueNumber),
}

impl Target {
    /// 0.9.0 stripped a final `.git` even from a bare repository name.
    pub fn legacy_dot_git_key(&self) -> Option<Self> {
        let (repo, number) = match self {
            Self::Repo(repo) => (repo, None),
            Self::Issue(repo, number) => (repo, Some(*number)),
        };
        let name = repo
            .name
            .strip_suffix(".git")
            .filter(|s| valid_segment(s))?;
        let repo = Repo {
            owner: repo.owner.clone(),
            name: name.to_owned(),
        };
        Some(match number {
            Some(number) => Self::Issue(repo, number),
            None => Self::Repo(repo),
        })
    }

    /// A stored key is already a path. A leading `www.` or trailing `.git`
    /// belongs to the name, even if it would be stripped from a pasted URL.
    pub fn from_key(input: &str) -> Result<Self> {
        match input.split_once('#') {
            Some((path, number)) => Ok(Self::Issue(
                Repo::from_path(path, input)?,
                parse_number(number, input)?,
            )),
            None => Ok(Self::Repo(Repo::from_path(input, input)?)),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo(repo) => write!(f, "{repo}"),
            Self::Issue(repo, number) => write!(f, "{repo}#{}", number.get()),
        }
    }
}

impl FromStr for Target {
    type Err = anyhow::Error;

    /// `owner/repo`, `owner/repo#12`, or the github.com URL of either
    /// (`.../issues/12` and `.../pull/12` both name number 12; a URL's
    /// `?query` and `#fragment` are ignored).
    fn from_str(input: &str) -> Result<Self> {
        let path = strip_url(input);
        if let Some((repo, number)) = path.split_once('#') {
            return Ok(Self::Issue(
                Repo::from_path(repo.trim_end_matches('/'), input)?,
                parse_number(number, input)?,
            ));
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() == 4 && matches!(parts[2], "issues" | "pull") {
            let repo = Repo::from_path(&format!("{}/{}", parts[0], parts[1]), input)?;
            return Ok(Self::Issue(repo, parse_number(parts[3], input)?));
        }
        Ok(Self::Repo(Repo::from_path(path, input)?))
    }
}

fn parse_number(text: &str, input: &str) -> Result<IssueNumber> {
    text.parse::<i64>()
        .ok()
        .and_then(IssueNumber::new)
        .ok_or_else(|| anyhow!("bad issue number in {input:?}"))
}

/// What an agent said about a target; the note and tags carry the precise
/// reading. None of them stops anyone.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, serde::Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// No agent can do it, for example AI banned, no outside pull requests, or
    /// already fixed.
    Skip,
    /// Looks worth doing.
    Shortlist,
    /// Something worth knowing.
    Info,
    /// I am working on this.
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
}

impl FromStr for Status {
    type Err = anyhow::Error;
    fn from_str(input: &str) -> Result<Self> {
        match input {
            "skip" => Ok(Self::Skip),
            "shortlist" => Ok(Self::Shortlist),
            "info" => Ok(Self::Info),
            "wip" => Ok(Self::Wip),
            other => bail!("unknown status {other:?} (expected skip, shortlist, info or wip)"),
        }
    }
}

/// A free-form tag: lowercase, no spaces, at most 48 characters, e.g.
/// `ai:banned`, `ai:human-review-required`, `issue:assigned`.
pub fn normalize_tag(tag: &str) -> Result<String> {
    let tag = tag.trim().to_lowercase();
    if tag.is_empty()
        || tag.chars().count() > 48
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
        for (pasted, key) in [
            ("https://github.com/o/r/issues/5#issuecomment-123", "o/r#5"),
            ("https://github.com/o/r/issues/5?x=1", "o/r#5"),
            ("https://github.com/o/r/pull/6/?tab=files#top", "o/r#6"),
            ("https://github.com/o/r#readme", "o/r"),
            ("HTTPS://GitHub.com/O/R", "o/r"),
            ("www.github.com/o/r", "o/r"),
            ("http://www.github.com/o/r/", "o/r"),
            ("github.com/o/r/issues/5", "o/r#5"),
            ("github.com/o/r#12", "o/r#12"),
            ("https://github.com/o/r#12", "o/r#12"),
            (" o/r#5 ", "o/r#5"),
        ] {
            let target: Target = pasted.parse().unwrap();
            assert_eq!(target.to_string(), key, "{pasted}");
        }
        let repo: Repo = "https://github.com/O/R#readme".parse().unwrap();
        assert_eq!(repo.key(), "o/r");
    }

    #[test]
    fn bare_keys_round_trip_even_when_they_look_like_urls() {
        for repo in [
            "o/r.git",
            "o/r.git.git",
            "www.o/r",
            "github.com/r",
            "www.github.com/r",
        ] {
            assert_eq!(repo.parse::<Repo>().unwrap().key(), repo);
            for key in [repo.to_owned(), format!("{repo}#1")] {
                let target: Target = key.to_uppercase().parse().unwrap();
                assert_eq!(target.to_string(), key);
                assert_eq!(key.parse::<Target>().unwrap(), target);
            }
        }
        for (url, key) in [
            ("github.com/o/r.git", "o/r"),
            ("https://github.com/www.o/r.git.git", "www.o/r.git"),
            ("https://github.com/o/r.git/issues/1", "o/r.git#1"),
            ("https://github.com/github.com/r/pull/2", "github.com/r#2"),
        ] {
            assert_eq!(url.parse::<Target>().unwrap().to_string(), key);
        }
    }

    #[test]
    fn issue_numbers_fit_the_database_key() {
        assert!("o/r#-1".parse::<Target>().is_err());
        let max = i64::MAX as u64;
        for prefix in [
            "o/r#",
            "github.com/o/r#",
            "https://github.com/o/r/issues/",
            "https://github.com/o/r/pull/",
        ] {
            for number in [1, max] {
                let target: Target = format!("{prefix}{number}").parse().unwrap();
                assert_eq!(target.to_string(), format!("o/r#{number}"));
            }
            for number in [0, max + 1, u64::MAX] {
                let input = format!("{prefix}{number}");
                assert!(input.parse::<Target>().is_err(), "{input}");
            }
        }
    }

    #[test]
    fn statuses_and_tags() {
        assert_eq!(normalize_tag(" AI:Banned ").unwrap(), "ai:banned");
        assert_eq!(normalize_tag("ÉCOLE:x").unwrap(), "école:x");
        assert_eq!(normalize_tag(&"é".repeat(48)).unwrap(), "é".repeat(48));
        assert!(normalize_tag(&"é".repeat(49)).is_err());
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
