//! The fields shared by positional targets or supplied per batch entry.

use crate::model::{normalize_tag, Status, Target};
use crate::store::Mark;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

pub struct Change {
    pub entry: Option<usize>,
    pub status: Status,
    pub details: Details,
    /// None writes over whatever is there.
    pub expected: Option<Expected>,
}

impl Change {
    pub fn requires_mark(&self) -> bool {
        matches!(self.details, Details::EditTags { .. })
            || self.expected.as_ref().is_some_and(|e| e.mark.is_some())
    }

    pub fn legacy_claim_key(&self, target: &Target) -> Option<Target> {
        match &self.expected {
            Some(Expected { mark: None, .. }) => target.legacy_dot_git_key(),
            _ => None,
        }
    }

    pub fn keep(status: Status) -> Self {
        Self {
            entry: None,
            status,
            details: Details::Keep,
            expected: None,
        }
    }

    pub fn new(status: Status, note: &str, tags: &[String]) -> Result<Self> {
        let note = checked_note(status, note)?.to_owned();
        let tags = normalized_tags(tags)?.into_iter().collect();
        Ok(Self {
            entry: None,
            status,
            details: Details::Replace { note, tags },
            expected: None,
        })
    }

    pub fn edit_tags(status: Status, add: &[String], remove: &[String]) -> Result<Self> {
        let add = normalized_tags(add)?;
        let remove = normalized_tags(remove)?;
        if let Some(tag) = add.intersection(&remove).next() {
            bail!("cannot use both --add-tag and --remove-tag for {tag:?}");
        }
        Ok(Self {
            details: Details::EditTags { add, remove },
            ..Self::keep(status)
        })
    }

    /// Resolve details from the row that passed the guard. Validate the note
    /// without trimming it, since older marks may have surrounding spaces.
    pub fn resolve<'a>(&'a self, old: Option<&'a Mark>) -> Result<(&'a str, Cow<'a, [String]>)> {
        let (add, remove) = match &self.details {
            Details::Replace { note, tags } => return Ok((note, Cow::Borrowed(tags))),
            Details::Keep => {
                let (note, tags) = match old {
                    Some(old) => (old.note.as_str(), old.tags.as_slice()),
                    None => ("", &[][..]),
                };
                checked_note(self.status, note)?;
                for tag in tags {
                    normalize_tag(tag)?;
                }
                return Ok((note, Cow::Borrowed(tags)));
            }
            Details::EditTags { add, remove } => (add, remove),
        };

        let old = old.context("cannot edit tags on an unmarked target")?;
        checked_note(self.status, &old.note)?;
        // Older marks may contain distinct spellings of the same normalized
        // tag. Compare normalized keys but keep the original strings.
        let mut pending = add.clone();
        let mut edited = Vec::new();
        for tag in &old.tags {
            let key = normalize_tag(tag)?;
            pending.remove(&key);
            if !remove.contains(&key) {
                edited.push(tag.clone());
            }
        }
        if !pending.is_empty() {
            edited.extend(pending);
            edited.sort();
        }
        Ok((&old.note, Cow::Owned(edited)))
    }
}

fn normalized_tags(tags: &[String]) -> Result<BTreeSet<String>> {
    tags.iter().map(|tag| normalize_tag(tag)).collect()
}

pub enum Details {
    Replace {
        note: String,
        tags: Vec<String>,
    },
    Keep,
    EditTags {
        add: BTreeSet<String>,
        remove: BTreeSet<String>,
    },
}

/// What the caller read on a target, to be compared under the write lock.
pub struct Expected {
    /// None: the target had no mark.
    pub mark: Option<Mark>,
    /// The error when something else is there.
    pub conflict: String,
}

impl Expected {
    fn unmarked(option: &str) -> Self {
        Self {
            mark: None,
            conflict: format!("{option}: the target has a mark"),
        }
    }

    /// The original mark verbatim. `option` is where the caller gave it.
    fn unchanged(option: &str, text: &str, target: &Target) -> Result<Self> {
        if !text.starts_with('{') {
            bail!("{option} expects a JSON mark object");
        }
        let mark: Mark =
            serde_json::from_str(text).with_context(|| format!("invalid {option} mark"))?;
        Self::snapshot(option, mark, target)
    }

    fn snapshot(option: &str, mark: Mark, target: &Target) -> Result<Self> {
        if mark.target != target.to_string() {
            bail!("{option} expects the mark for {target}");
        }
        Ok(Self {
            mark: Some(mark),
            conflict: format!("{option}: the mark changed or was removed"),
        })
    }
}

fn one_target<'a>(option: &str, targets: &'a [Target]) -> Result<&'a Target> {
    match targets {
        [target] => Ok(target),
        _ => bail!("{option} requires exactly one target"),
    }
}

pub fn if_unmarked(targets: &[Target]) -> Result<Expected> {
    one_target("--if-unmarked", targets)?;
    Ok(Expected::unmarked("--if-unmarked"))
}

/// Reads the value of `--if-unchanged`, before taking the write lock.
pub fn if_unchanged(input: String, targets: &[Target]) -> Result<Expected> {
    let target = one_target("--if-unchanged", targets)?;
    let text = if input == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading --if-unchanged from stdin")?
    } else {
        input
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).trim_start();
    Expected::unchanged("--if-unchanged", text, target)
}

fn checked_note(status: Status, note: &str) -> Result<&str> {
    let note = crate::one_line("--note", note)?;
    if matches!(status, Status::Skip | Status::Info) && note.is_empty() {
        bail!(
            "--note is required for {}: say what you found and where, in your own words",
            status.as_str()
        );
    }
    Ok(note)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry<'a> {
    target: String,
    status: String,
    #[serde(default, deserialize_with = "present")]
    note: Option<String>,
    #[serde(default, deserialize_with = "present")]
    tags: Option<Vec<String>>,
    #[serde(default)]
    keep_details: bool,
    #[serde(default)]
    if_unmarked: bool,
    #[serde(default, borrow, deserialize_with = "present")]
    if_unchanged: Option<&'a RawValue>,
}

/// Only a missing field is absent, even when the value is null.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    field: D,
) -> Result<Option<T>, D::Error> {
    Deserialize::deserialize(field).map(Some)
}

/// Context for an input row. Keep it available even if its mark was deleted.
#[derive(Clone, Debug)]
pub struct Location {
    pub entry: Option<usize>,
    pub target: Option<String>,
}

impl Location {
    fn in_array(number: usize, raw: &RawValue, locate: fn(&str) -> Result<Target>) -> Self {
        // A bad sibling field may have stopped deserialization before the target.
        #[derive(Deserialize)]
        struct Key {
            target: String,
        }
        let target = if raw.get().starts_with('{') {
            serde_json::from_str::<Key>(raw.get())
                .ok()
                .and_then(|key| locate(&key.target).ok())
        } else {
            None
        };
        Self {
            entry: Some(number),
            target: target.map(|t| t.to_string()),
        }
    }
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.entry, &self.target) {
            (Some(n), Some(target)) => write!(f, "entry {n} ({target})"),
            (Some(n), None) => write!(f, "entry {n}"),
            (None, Some(target)) => f.write_str(target),
            (None, None) => unreachable!(),
        }
    }
}

fn batch_target(target: Target, seen: &mut HashSet<Target>) -> Result<Target> {
    if !seen.insert(target.clone()) {
        bail!("duplicate target {target}");
    }
    Ok(target)
}

fn entry(raw: &RawValue, seen: &mut HashSet<Target>) -> Result<(Target, Change)> {
    let entry: Entry = serde_json::from_str(raw.get())?;
    let target = batch_target(entry.target.parse()?, seen)?;
    let status = entry.status.parse()?;
    let mut change = if entry.keep_details {
        if entry.note.is_some() || entry.tags.is_some() {
            bail!("keep_details cannot be combined with note or tags");
        }
        Change::keep(status)
    } else {
        Change::new(
            status,
            entry.note.as_deref().unwrap_or_default(),
            entry.tags.as_deref().unwrap_or_default(),
        )?
    };
    change.expected = match (entry.if_unmarked, entry.if_unchanged) {
        (true, Some(_)) => bail!("if_unmarked cannot be combined with if_unchanged"),
        (true, None) => Some(Expected::unmarked("if_unmarked")),
        (false, Some(mark)) => Some(Expected::unchanged("if_unchanged", mark.get(), &target)?),
        (false, None) => None,
    };
    Ok((target, change))
}

pub fn read_batch(path: Option<&Path>) -> Result<Vec<(Target, Change)>> {
    let mut seen = HashSet::new();
    let entries = read_array(path, str::parse, |number, raw| {
        let (target, mut change) = entry(raw, &mut seen)?;
        change.entry = Some(number);
        Ok((target, change))
    })?;
    // A write would create both keys even if neither existed when previewed.
    for (target, change) in &entries {
        if let Some(legacy) = change.legacy_claim_key(target).filter(|t| seen.contains(t)) {
            return Err(anyhow::anyhow!(
                "cannot claim {target} as unmarked: the batch also writes its 0.9.0 key {legacy}"
            ))
            .context(Location {
                entry: change.entry,
                target: Some(target.to_string()),
            });
        }
    }
    Ok(entries)
}

/// Each saved mark supplies both the target and the exact value to remove.
pub fn read_removals(path: &Path) -> Result<Vec<(Target, Expected)>> {
    let mut seen = HashSet::new();
    // A pasted URL can identify a bad entry but cannot stand in for a saved key.
    let locate = |text: &str| Target::from_key(text).or_else(|_| text.parse());
    read_array(Some(path), locate, |_, raw| {
        let mark: Mark = serde_json::from_str(raw.get())?;
        let target = batch_target(Target::from_key(&mark.target)?, &mut seen)?;
        let expected = Expected::snapshot("--file", mark, &target)?;
        Ok((target, expected))
    })
}

/// Read a nonempty array from a file or stdin, locating errors in individual marks.
fn read_array<T>(
    path: Option<&Path>,
    locate: fn(&str) -> Result<Target>,
    mut decode: impl FnMut(usize, &RawValue) -> Result<T>,
) -> Result<Vec<T>> {
    let (text, source) = match path {
        Some(path) => (std::fs::read_to_string(path), path.display().to_string()),
        None => (std::io::read_to_string(std::io::stdin()), "stdin".into()),
    };
    let text = text.with_context(|| format!("reading {source}"))?;
    // Decode each object separately so even a missing or repeated field has an entry number.
    let entries: Vec<&RawValue> =
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
            .with_context(|| format!("expected a JSON array in {source}"))?;
    if entries.is_empty() {
        bail!("{source} contains no marks");
    }
    entries
        .into_iter()
        .enumerate()
        .map(|(i, raw)| {
            let number = i + 1;
            // Serde can also deserialize a struct from a positional array.
            if raw.get().starts_with('{') {
                decode(number, raw)
            } else {
                Err(anyhow::anyhow!("expected a mark object"))
            }
            .with_context(|| Location::in_array(number, raw, locate))
            .with_context(|| source.clone())
        })
        .collect()
}
