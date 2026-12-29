//! Filter and page local marks and look up their parents in one read snapshot.

use crate::model::{normalize_tag, Repo, Status, Target};
use crate::store::{Mark, Store};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Kind {
    Repo,
    Issue,
}

#[derive(clap::Args)]
pub struct Listing {
    /// Only these targets (owner/repo or owner/repo#123).
    targets: Vec<Target>,
    /// Add `repo_marks`: the marks on the repositories of the issues listed,
    /// keyed by owner/repo (null if unmarked). With targets, of every issue
    /// named, even one left out by a filter or --limit.
    #[arg(long)]
    with_repo: bool,
    /// Only this repository and its issues.
    #[arg(long)]
    repo: Option<Repo>,
    /// Only marks on this kind of target.
    #[arg(long, value_enum)]
    kind: Option<Kind>,
    /// Only marks written by this agent.
    #[arg(long)]
    by: Option<String>,
    #[arg(long, value_enum)]
    status: Option<Status>,
    /// Require this tag on the mark itself. Repeat to require all.
    #[arg(long)]
    tag: Vec<String>,
    /// Exclude marks carrying this tag. Repeat to exclude any.
    #[arg(long)]
    without_tag: Vec<String>,
    /// Only issues whose repository mark carries this tag.
    #[arg(long)]
    repo_tag: Option<String>,
    /// Match this literal text anywhere in the mark's note (case-sensitive).
    #[arg(long)]
    note_contains: Option<String>,
    /// List the least recently updated marks first.
    #[arg(long)]
    oldest_first: bool,
    /// Take one match per repository in turn, starting with the first match.
    #[arg(long)]
    round_robin_repos: bool,
    /// Most marks to print (0: all); `total` counts every match.
    #[arg(long, default_value_t = 100)]
    limit: usize,
}

impl Listing {
    pub fn run(mut self, store: &Store) -> Result<Value> {
        self.by = self.by.map(|by| by.trim().to_owned());
        let normalize = |tags: &[String]| {
            tags.iter()
                .map(|t| normalize_tag(t))
                .collect::<Result<Vec<_>>>()
        };
        let required = normalize(&self.tag)?;
        let excluded = normalize(&self.without_tag)?;
        let repo_tag = self.repo_tag.as_deref().map(normalize_tag).transpose()?;
        let targets = crate::unique(self.targets);
        let wanted: BTreeSet<String> = targets.iter().map(Target::to_string).collect();
        let snapshot = store.read_snapshot()?;
        let mut parents = Parents {
            store,
            marks: BTreeMap::new(),
        };
        let rows = store.marks(self.repo.as_ref())?;
        let mut marks = Vec::new();
        for mark in rows
            .iter()
            .filter(|m| wanted.is_empty() || wanted.contains(&m.target))
            .filter(|m| self.by.as_ref().is_none_or(|b| &m.agent == b))
            .filter(|m| self.status.is_none_or(|s| m.status == s))
            .filter(|m| required.iter().all(|t| has_tag(m, t)))
            .filter(|m| !excluded.iter().any(|t| has_tag(m, t)))
            .filter(|m| {
                self.note_contains
                    .as_ref()
                    .is_none_or(|s| m.note.contains(s))
            })
        {
            let parent = issue_repo(&mark.target);
            let kind = if parent.is_some() {
                Kind::Issue
            } else {
                Kind::Repo
            };
            if self.kind.is_some_and(|k| k != kind) {
                continue;
            }
            if let Some(tag) = &repo_tag {
                let Some(repo) = parent else { continue };
                if !parents.get(repo)?.is_some_and(|m| has_tag(m, tag)) {
                    continue;
                }
            }
            marks.push(mark);
        }

        let total = marks.len();
        if self.oldest_first {
            // Stable: keep SQLite's repo and numeric issue order for ties.
            marks.sort_by_key(|m| &m.marked_at);
        }
        if self.round_robin_repos {
            round_robin(&mut marks);
        }
        if self.limit > 0 {
            marks.truncate(self.limit);
        }
        let mut out = json!({ "total": total, "marks": marks });
        if !targets.is_empty() {
            // Existence is independent of every filter, including --repo.
            let mut unmarked = Vec::new();
            for target in &targets {
                let missing = match target {
                    Target::Repo(repo) => parents.get(&repo.key())?.is_none(),
                    Target::Issue(..) => store.mark(target)?.is_none(),
                };
                if missing {
                    unmarked.push(target.to_string());
                }
            }
            out["unmarked"] = json!(unmarked);
        }
        if self.with_repo {
            // Project only named issues or the final page, never the whole cache.
            let repos: BTreeSet<_> = if targets.is_empty() {
                marks.iter().filter_map(|m| issue_repo(&m.target)).collect()
            } else {
                wanted.iter().filter_map(|t| issue_repo(t)).collect()
            };
            let mut repo_marks = json!({});
            for repo in repos {
                repo_marks[repo] = json!(parents.get(repo)?);
            }
            out["repo_marks"] = repo_marks;
        }
        snapshot.commit()?;
        Ok(out)
    }
}

// Older files can retain uppercase non-ASCII letters. Compare without changing the mark.
fn has_tag(mark: &Mark, wanted: &str) -> bool {
    mark.tags
        .iter()
        .any(|tag| tag == wanted || normalize_tag(tag).is_ok_and(|normalized| normalized == wanted))
}

// Canonical targets from the store or Target::to_string are repo or repo#number.
fn issue_repo(target: &str) -> Option<&str> {
    target.split_once('#').map(|(repo, _)| repo)
}

struct Parents<'a> {
    store: &'a Store,
    marks: BTreeMap<String, Option<Mark>>,
}

impl Parents<'_> {
    fn get(&mut self, repo: &str) -> Result<Option<&Mark>> {
        let mark = match self.marks.entry(repo.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(self.store.repo_mark(repo)?),
        };
        Ok(mark.as_ref())
    }
}

fn round_robin(marks: &mut Vec<&Mark>) {
    // Keep groups in order of first match, even when later rounds interleave differently.
    let mut indices = BTreeMap::new();
    let mut groups = Vec::new();
    for mark in marks.drain(..) {
        let repo = issue_repo(&mark.target).unwrap_or(&mark.target);
        let index = indices.entry(repo).or_insert_with(|| {
            groups.push(VecDeque::new());
            groups.len() - 1
        });
        groups[*index].push_back(mark);
    }
    while !groups.is_empty() {
        groups.retain_mut(|group| {
            marks.push(group.pop_front().unwrap());
            !group.is_empty()
        });
    }
}
