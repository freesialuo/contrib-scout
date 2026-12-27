//! The fields shared by positional targets or supplied per entry in a file.

use crate::model::{normalize_tag, Status, Target};
use crate::store::Mark;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashSet;
use std::path::Path;

pub struct Change {
    pub status: Status,
    /// None keeps this target's details from the row read under the write lock.
    pub details: Option<Details>,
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

/// Read the original mark verbatim, before taking the write lock.
pub fn read_expected(input: String, targets: &[Target]) -> Result<Mark> {
    let [target] = targets else {
        bail!("--if-unchanged requires exactly one target");
    };
    let text = if input == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading --if-unchanged from stdin")?
    } else {
        input
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).trim_start();
    if !text.starts_with('{') {
        bail!("--if-unchanged expects a JSON mark object");
    }
    let mark: Mark = serde_json::from_str(text).context("invalid --if-unchanged mark")?;
    if mark.target != target.to_string() {
        bail!("--if-unchanged expects the mark for {target}");
    }
    Ok(mark)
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
struct Entry {
    target: String,
    status: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    tags: Vec<String>,
}

fn entry(raw: &RawValue, seen: &mut HashSet<Target>) -> Result<(Target, Change)> {
    if !raw.get().starts_with('{') {
        bail!("expected a mark object");
    }
    let entry: Entry = serde_json::from_str(raw.get())?;
    let target: Target = entry.target.parse()?;
    if !seen.insert(target.clone()) {
        bail!("duplicate target {target}");
    }
    let change = Change::new(entry.status.parse()?, &entry.note, &entry.tags)?;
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
            entry(raw, &mut seen).with_context(|| format!("{}, entry {}", path.display(), i + 1))
        })
        .collect()
}
