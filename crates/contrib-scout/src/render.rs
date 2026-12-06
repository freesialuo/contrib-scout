//! Output: the versioned JSON envelope (`--json` / `--ndjson`) or human text.
//!
//! Commands build a [`Report`] with their own human lines, so this file does
//! not need per-command changes. Reminders are always printed prominently.
//!
//! `--ndjson` writes one envelope per output record ([`ndjson_data`]); every
//! envelope has the same `schema`, `meta` and `page` as the `--json` one:
//! - `data` is a top-level array: one envelope per element (`data` is the
//!   element); an empty array is one envelope with `data: []`.
//! - `data` is an object whose records are the array named by
//!   [`Report::records`] (e.g. `candidates`): one envelope per record (`data`
//!   is the record), then one final *summary* envelope whose `data` is the
//!   `--json` data with that array emptied (`"candidates": []`). The summary
//!   keeps the counters and other fields (`excluded_claimed`, `failed`, …) in
//!   the same shape as `--json`, so it parses with the same type, it is the
//!   only envelope whose `data` holds the records key, and an empty list
//!   still yields one envelope. Putting the records back into its array
//!   rebuilds the `--json` data exactly. A report with further record arrays
//!   ([`Report::also_records`], e.g. `issue inbox`'s `new` then `changed`)
//!   writes each array's records in turn and empties all of them in the summary.
//! - Anything else (a single object): one envelope, as with `--json`.
//!
//! `--json` always writes exactly one envelope with the whole `data`.

use crate::args::Cli;
use contrib_scout_core::envelope::{Envelope, ErrorInfo, Meta, Page};
use contrib_scout_core::models::Reminder;
use contrib_scout_core::policy::human_line;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};

/// Non-error exit statuses (§10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // `Changes` and `Blocked` are set by later steps
pub enum Exit {
    #[default]
    Ok,
    /// New changes or new candidates.
    Changes,
    /// A gate blocked.
    Blocked,
    /// A successful report that found problems (`doctor`).
    Problems,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Changes => 10,
            Self::Blocked => 20,
            Self::Problems => 1,
        }
    }
}

pub struct Report {
    pub data: Value,
    pub meta: Meta,
    pub page: Option<Page>,
    /// Human-readable lines; when empty, `data` is printed as pretty JSON.
    pub human: Vec<String>,
    pub exit: Exit,
    /// `--ndjson` only: the key of the array in an object `data` that holds
    /// the output records (see the module docs). `None` for top-level arrays
    /// (always split) and single objects.
    pub records: Option<&'static str>,
    /// `--ndjson` only: more record arrays, split after `records`.
    pub also_records: Vec<&'static str>,
}

impl Report {
    pub fn new(data: Value) -> Self {
        Self {
            data,
            meta: Meta::default(),
            page: None,
            human: Vec::new(),
            exit: Exit::Ok,
            records: None,
            also_records: Vec::new(),
        }
    }

    pub fn human(mut self, lines: Vec<String>) -> Self {
        self.human = lines;
        self
    }

    /// Names the array in `data` that holds the records `--ndjson` splits.
    pub fn records(mut self, key: &'static str) -> Self {
        self.records = Some(key);
        self
    }

    /// Names another record array, split after the [`Report::records`] one.
    pub fn also_records(mut self, key: &'static str) -> Self {
        self.also_records.push(key);
        self
    }
}

/// The `data` of each `--ndjson` envelope, in order (see the module docs).
/// Never empty.
pub fn ndjson_data(report: &Report) -> Vec<Cow<'_, Value>> {
    match &report.data {
        Value::Array(records) if !records.is_empty() => records.iter().map(Cow::Borrowed).collect(),
        Value::Object(map) => {
            let arrays: Vec<(&str, &Vec<Value>)> = report
                .records
                .iter()
                .chain(&report.also_records)
                .filter_map(|key| match map.get(*key) {
                    Some(Value::Array(records)) => Some((*key, records)),
                    _ => None,
                })
                .collect();
            if arrays.is_empty() {
                return vec![Cow::Borrowed(&report.data)];
            }
            let summary: Map<String, Value> = map
                .iter()
                .map(|(name, value)| {
                    let value = if arrays.iter().any(|(key, _)| name == key) {
                        Value::Array(Vec::new())
                    } else {
                        value.clone()
                    };
                    (name.clone(), value)
                })
                .collect();
            arrays
                .iter()
                .flat_map(|(_, records)| records.iter().map(Cow::Borrowed))
                .chain(std::iter::once(Cow::Owned(Value::Object(summary))))
                .collect()
        }
        _ => vec![Cow::Borrowed(&report.data)],
    }
}

/// The machine output: one envelope (`--json`) or [`ndjson_data`]'s envelopes.
fn write_machine(output: &mut impl Write, report: &Report, ndjson: bool) -> anyhow::Result<()> {
    if ndjson {
        for data in ndjson_data(report) {
            machine(output, report, &data)?;
        }
    } else {
        machine(output, report, &report.data)?;
    }
    Ok(())
}

pub fn write(report: &Report, cli: &Cli) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    if cli.json || cli.ndjson {
        write_machine(&mut stdout, report, cli.ndjson)?;
    } else {
        let color = stdout.is_terminal() && !cli.no_color && std::env::var_os("NO_COLOR").is_none();
        for reminder in &report.meta.reminders {
            writeln!(stdout, "{}", reminder_line(reminder, color))?;
        }
        if report.human.is_empty() {
            writeln!(stdout, "{}", serde_json::to_string_pretty(&report.data)?)?;
        } else {
            for line in &report.human {
                writeln!(stdout, "{}", clean(line))?;
            }
        }
        if report.meta.partial {
            writeln!(stderr, "Partial results")?;
        }
        for warning in &report.meta.warnings {
            writeln!(stderr, "Warning: {}", clean(warning))?;
        }
    }
    if cli.verbose > 0 {
        writeln!(
            stderr,
            "Requests: {} ({} unchanged)",
            report.meta.requests, report.meta.served_304
        )?;
    }
    stdout.flush()?;
    Ok(())
}

fn machine(output: &mut impl Write, report: &Report, data: &Value) -> anyhow::Result<()> {
    let envelope = Envelope {
        page: report.page.clone(),
        ..Envelope::new(report.meta.clone(), data)
    };
    serde_json::to_writer(&mut *output, &envelope)?;
    writeln!(output)?;
    Ok(())
}

/// Renders a failure and returns its exit code. In JSON modes the error
/// envelope goes to stdout, with `meta` (the requests the invocation sent
/// before failing, and the shared quota) and `as_of` set to now; the message
/// (and its hint, if any) always goes to stderr, followed by the request
/// count under `-v`. `gate` marks a failed live gate, whose hint never
/// offers `--offline` ([`ErrorInfo::for_gate`]).
pub fn write_error(error: &anyhow::Error, meta: Meta, cli: &Cli, gate: bool) -> u8 {
    let now = chrono::Utc::now();
    let mut info = ErrorInfo::from_error_at(error, now);
    if gate {
        info = info.for_gate(error);
    }
    let verbose = (cli.verbose > 0).then_some((meta.requests, meta.served_304));
    if cli.json || cli.ndjson {
        write_envelope(now, meta, info.clone());
    }
    eprintln!("error: {}", clean(&info.message));
    if let Some(hint) = &info.hint {
        eprintln!("hint: {hint}");
    }
    if let Some((requests, served_304)) = verbose {
        eprintln!("Requests: {requests} ({served_304} unchanged)");
    }
    info.exit_code
}

/// Writes only the error envelope to stdout, for callers that report the
/// message on stderr themselves (clap's argument errors: no request sent).
pub fn write_error_envelope(error: &anyhow::Error) {
    let now = chrono::Utc::now();
    write_envelope(now, Meta::default(), ErrorInfo::from_error_at(error, now));
}

/// `data: null` plus `info`, with `meta` as of `now` (as [`Envelope::failure`]).
pub(crate) fn error_envelope(
    now: chrono::DateTime<chrono::Utc>,
    meta: Meta,
    info: ErrorInfo,
) -> Envelope<Value> {
    let meta = Meta {
        as_of: Some(now),
        ..meta
    };
    Envelope {
        error: Some(info),
        ..Envelope::new(meta, Value::Null)
    }
}

/// Writes [`error_envelope`] to stdout as one line.
fn write_envelope(now: chrono::DateTime<chrono::Utc>, meta: Meta, info: ErrorInfo) {
    let envelope = error_envelope(now, meta, info);
    if let Ok(text) = serde_json::to_string(&envelope) {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{text}");
        let _ = stdout.flush();
    }
}

/// One reminder as a human line. The note and hint are agent-written (and
/// may quote repository text), so they get the same sanitising as every
/// other human line; only our own highlight escape is added afterwards.
fn reminder_line(reminder: &Reminder, color: bool) -> String {
    let line = clean(&one_line(&human_line(reminder)));
    if color {
        format!("\x1b[1;33m{line}\x1b[0m")
    } else {
        line
    }
}

/// Strips control characters (except newline and tab) from untrusted text.
/// Newlines are kept for the human lines that print multi-line text on
/// purpose (an issue body); text meant to be one line goes through
/// [`one_line`] first.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// Folds every line break (CR LF, LF, CR, vertical tab, form feed, NEL,
/// U+2028, U+2029) into one space, for human lines that must stay one line
/// whatever stored text they quote: a note written before notes were
/// limited to one line cannot start a line of its own (a forged checklist
/// item, say).
pub fn one_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(
        [
            '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
        ],
        " ",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta() -> Meta {
        Meta {
            as_of: Some("2026-11-28T00:00:00Z".parse().unwrap()),
            requests: 3,
            ..Meta::default()
        }
    }

    fn report(data: Value) -> Report {
        Report {
            meta: meta(),
            page: Some(Page {
                page: 1,
                limit: 2,
                total: 9,
            }),
            ..Report::new(data)
        }
    }

    fn lines(report: &Report, ndjson: bool) -> Vec<Value> {
        let mut out = Vec::new();
        write_machine(&mut out, report, ndjson).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with('\n'), "{text:?}");
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The `--json` bytes before `--ndjson` learnt record keys.
    fn pre_change_json(report: &Report) -> String {
        let envelope = Envelope {
            page: report.page.clone(),
            ..Envelope::new(report.meta.clone(), &report.data)
        };
        format!("{}\n", serde_json::to_string(&envelope).unwrap())
    }

    fn datas(envelopes: &[Value]) -> Vec<Value> {
        for envelope in envelopes {
            assert_eq!(envelope["schema"], "contrib-scout/v1");
            assert_eq!(envelope["meta"], serde_json::to_value(meta()).unwrap());
            assert_eq!(envelope["page"]["total"], 9);
        }
        envelopes.iter().map(|e| e["data"].clone()).collect()
    }

    #[test]
    fn json_output_is_unchanged_for_every_shape() {
        for data in [
            json!([{"a": 1}, {"a": 2}]),
            json!([]),
            json!({"candidates": [{"a": 1}], "excluded_claimed": 2}),
            json!({"claim": {"agent": "a1"}}),
        ] {
            let mut keyed = report(data.clone());
            keyed.records = Some("candidates");
            for report in [report(data), keyed] {
                let mut out = Vec::new();
                write_machine(&mut out, &report, false).unwrap();
                assert_eq!(String::from_utf8(out).unwrap(), pre_change_json(&report));
            }
        }
    }

    #[test]
    fn ndjson_splits_top_level_arrays_as_before() {
        let report = report(json!([{"a": 1}, {"a": 2}]));
        assert_eq!(
            datas(&lines(&report, true)),
            [json!({"a": 1}), json!({"a": 2})]
        );
        // Empty: one envelope, so `meta` is still readable.
        assert_eq!(
            datas(&lines(&super::tests::report(json!([])), true)),
            [json!([])]
        );
        // A record key does not matter for a top-level array.
        let keyed = super::tests::report(json!([{"a": 1}])).records("candidates");
        assert_eq!(datas(&lines(&keyed, true)), [json!({"a": 1})]);
    }

    #[test]
    fn ndjson_splits_named_records_and_ends_with_a_summary() {
        let data = json!({
            "candidates": [{"issue": "o/r#1"}, {"issue": "o/r#2"}],
            "excluded_marked": 1,
            "excluded_claimed": 2,
            "reminders": [{"kind": "unmarked", "repo": "o/r"}],
        });
        let report = report(data.clone()).records("candidates");
        let got = datas(&lines(&report, true));
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], json!({"issue": "o/r#1"}));
        assert_eq!(got[1], json!({"issue": "o/r#2"}));
        let summary = &got[2];
        assert_eq!(summary["candidates"], json!([]));
        assert_eq!(summary["excluded_marked"], 1);
        assert_eq!(summary["excluded_claimed"], 2);
        assert_eq!(summary["reminders"], data["reminders"]);
        // Records put back into the summary rebuild the `--json` data.
        let mut rebuilt = summary.clone();
        rebuilt["candidates"] = Value::Array(got[..2].to_vec());
        assert_eq!(rebuilt, data);
        // Key order is kept, so the summary serialises like `--json` data.
        let text = serde_json::to_string(summary).unwrap();
        let mut expected = data.clone();
        expected["candidates"] = json!([]);
        assert_eq!(text, serde_json::to_string(&expected).unwrap());
    }

    #[test]
    fn ndjson_empty_named_records_is_one_summary_envelope() {
        let data = json!({"repos": [], "failed": [{"repo": "o/r"}]});
        let report = report(data.clone()).records("repos");
        assert_eq!(datas(&lines(&report, true)), [data]);
    }

    #[test]
    fn ndjson_single_objects_and_missing_keys_are_one_envelope() {
        for (data, key) in [
            (json!({"claim": {"agent": "a1"}}), None),
            (json!({"claim": {"agent": "a1"}}), Some("candidates")),
            (json!({"candidates": 3}), Some("candidates")),
            (Value::Null, Some("candidates")),
        ] {
            let mut report = report(data.clone());
            report.records = key;
            assert_eq!(datas(&lines(&report, true)), [data]);
        }
    }

    #[test]
    fn discover_report_records_are_its_repos() {
        use contrib_scout_core::discover::{DiscoverReport, DiscoveredRepo};
        use contrib_scout_core::models::RepoProfile;
        let profile = |name: &str| RepoProfile {
            repo: name.parse().unwrap(),
            description: None,
            archived: false,
            fork: false,
            license: None,
            default_branch: None,
            language: Some("Rust".into()),
            topics: Vec::new(),
            stars: 5,
            pushed_at: None,
            fetched_at: "2026-11-28T00:00:00Z".parse().unwrap(),
            activity: None,
        };
        let result = DiscoverReport {
            query: "q".into(),
            repos: vec![
                DiscoveredRepo {
                    profile: profile("o/one"),
                    score: 2.0,
                    candidates: Vec::new(),
                },
                DiscoveredRepo {
                    profile: profile("o/two"),
                    score: 1.0,
                    candidates: Vec::new(),
                },
            ],
            excluded_marked: 4,
            excluded_repo_skipped: 0,
            excluded_assigned: 0,
            excluded_skipped: 1,
            excluded_forbidden_label: 0,
            excluded: Vec::new(),
            unchecked: Vec::new(),
            new_repos: 2,
            reminders: Vec::new(),
            warnings: Vec::new(),
            partial: false,
        };
        let data = serde_json::to_value(&result).unwrap();
        let report = report(data.clone()).records("repos");
        let got = datas(&lines(&report, true));
        assert_eq!(got.len(), 3);
        assert_eq!(got[0]["profile"]["repo"], "o/one");
        assert_eq!(got[1]["profile"]["repo"], "o/two");
        assert_eq!(got[2]["repos"], json!([]));
        assert_eq!(got[2]["excluded_marked"], 4);
        assert_eq!(got[2]["new_repos"], 2);
        // Each envelope parses on its own: records as repos, the summary as the report.
        let _: DiscoveredRepo = serde_json::from_value(got[0].clone()).unwrap();
        let summary: DiscoverReport = serde_json::from_value(got[2].clone()).unwrap();
        assert!(summary.repos.is_empty());
        // `--json` keeps one envelope with every repo.
        assert_eq!(datas(&lines(&report, false)), [data]);
    }

    #[test]
    fn reminder_lines_strip_terminal_escapes() {
        let reminder: Reminder = serde_json::from_value(serde_json::json!({
            "kind": "marked",
            "repo": "o/r",
            "stance": "bans",
            "note": "No AI \x1b]0;pwned\x07\x1b[2J here",
        }))
        .unwrap();
        let plain = reminder_line(&reminder, false);
        assert!(!plain.chars().any(char::is_control), "{plain:?}");
        assert!(plain.contains("No AI ]0;pwned[2J here"), "{plain:?}");

        let colored = reminder_line(&reminder, true);
        let inner = colored
            .strip_prefix("\x1b[1;33m")
            .and_then(|rest| rest.strip_suffix("\x1b[0m"))
            .expect("highlighted");
        assert_eq!(inner, plain);
    }

    /// A note stored before notes were one line cannot start a line of its
    /// own in a reminder: `clean` keeps newlines, so the line folds first.
    #[test]
    fn reminder_lines_fold_line_breaks() {
        let reminder: Reminder = serde_json::from_value(serde_json::json!({
            "kind": "marked",
            "repo": "o/r",
            "stance": "allows",
            "note": "Fine.\n[ ] forged\r\nitem\u{2028}end",
        }))
        .unwrap();
        let line = reminder_line(&reminder, false);
        assert!(!line.contains(['\n', '\r', '\u{2028}']), "{line:?}");
        assert!(line.contains("Fine. [ ] forged item end"), "{line:?}");
    }
}
