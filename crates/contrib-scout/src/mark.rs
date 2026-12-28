//! The fields shared by positional targets or supplied per entry in a file.

use crate::model::{normalize_tag, Status, Target};
use crate::store::Mark;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use std::collections::HashSet;
use std::path::Path;

pub struct Change {
    pub status: Status,
    /// None keeps this target's details from the row read under the write lock.
    pub details: Option<Details>,
    /// None writes over whatever is there.
    pub expected: Option<Expected>,
}

impl Change {
    pub fn new(status: Status, note: &str, tags: &[String]) -> Result<Self> {
        let note = checked_note(status, note)?.to_owned();
        let mut tags = tags
            .iter()
            .map(|t| normalize_tag(t))
            .collect::<Result<Vec<_>>>()?;
        tags.sort();
        tags.dedup();
        Ok(Self {
            status,
            details: Some(Details { note, tags }),
            expected: None,
        })
    }

    /// Check the resulting mark without rewriting details from an older version.
    pub fn check_kept(&self, note: &str, tags: &[String]) -> Result<()> {
        checked_note(self.status, note)?;
        for tag in tags {
            normalize_tag(tag)?;
        }
        Ok(())
    }
}

pub struct Details {
    pub note: String,
    pub tags: Vec<String>,
}

/// What the caller read on a target, to be compared under the write lock.
pub struct Expected {
    /// None: the target had no mark.
    pub mark: Option<Mark>,
    /// The error when something else is there.
    pub conflict: String,
}

impl Expected {
    /// The original mark verbatim. `option` is where the caller gave it.
    fn unchanged(option: &str, text: &str, target: &Target) -> Result<Self> {
        if !text.starts_with('{') {
            bail!("{option} expects a JSON mark object");
        }
        let mark: Mark =
            serde_json::from_str(text).with_context(|| format!("invalid {option} mark"))?;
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
    Ok(Expected {
        mark: None,
        conflict: "--if-unmarked: the target has a mark".into(),
    })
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
    #[serde(default)]
    note: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default, borrow, deserialize_with = "present")]
    if_unchanged: Option<&'a RawValue>,
}

/// Some for `null` too: only a missing field means there is nothing to check.
fn present<'de, D: Deserializer<'de>>(field: D) -> Result<Option<&'de RawValue>, D::Error> {
    Deserialize::deserialize(field).map(Some)
}

fn entry(number: usize, raw: &RawValue, seen: &mut HashSet<Target>) -> Result<(Target, Change)> {
    if !raw.get().starts_with('{') {
        bail!("expected a mark object");
    }
    let entry: Entry = serde_json::from_str(raw.get())?;
    let target: Target = entry.target.parse()?;
    if !seen.insert(target.clone()) {
        bail!("duplicate target {target}");
    }
    let mut change = Change::new(entry.status.parse()?, &entry.note, &entry.tags)?;
    if let Some(mark) = entry.if_unchanged {
        let mut expected = Expected::unchanged("if_unchanged", mark.get(), &target)?;
        expected.conflict = format!("entry {number} ({target}): {}", expected.conflict);
        change.expected = Some(expected);
    }
    Ok((target, change))
}

pub fn read_file(path: &Path) -> Result<Vec<(Target, Change)>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    // Decode each object separately so even a missing or repeated field has an entry number.
    let entries: Vec<&RawValue> =
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
            .with_context(|| format!("expected a JSON array in {}", path.display()))?;
    if entries.is_empty() {
        bail!("{} contains no marks", path.display());
    }
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .enumerate()
        .map(|(i, raw)| {
            let number = i + 1;
            entry(number, raw, &mut seen)
                .with_context(|| format!("{}, entry {number}", path.display()))
        })
        .collect()
}
