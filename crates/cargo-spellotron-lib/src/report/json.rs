use crate::host::Host;
use crate::report::spool::Spool;
use crate::report::{FileFindings, Reporter, Summary};
use camino::Utf8Path;
use serde::Serialize;
use std::io;

/// The presentation a program reads: one JSON document describing the whole run.
///
/// One document, not one object per line, because the consumers people actually have — a CI
/// annotation step, a script, `jq` — all want to ask about the run as a whole. File entries are
/// encoded as they arrive and spill to bounded-memory temporary storage when necessary.
#[derive(Debug, Default)]
pub struct JsonReporter {
    files: Spool,
    failures: Spool,
}

impl JsonReporter {
    /// A reporter with nothing gathered yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            files: Spool::new(),
            failures: Spool::new(),
        }
    }

    #[cfg(test)]
    const fn for_spool_failure(sync_before_read: bool) -> Self {
        Self {
            files: Spool::for_failure_test(1, sync_before_read),
            failures: Spool::for_failure_test(1, sync_before_read),
        }
    }
}

/// One file's findings, as it appears in the document.
#[derive(Debug, Serialize)]
struct JsonFile {
    path: String,
    findings: Vec<JsonFinding>,
}

/// One misspelling, as it appears in the document.
#[derive(Debug, Serialize)]
struct JsonFinding {
    word: String,
    kind: &'static str,

    /// Why the word was reported: `spelling`, `capitalization`, `replace`, or `typo`. A consumer
    /// that wants to treat a configured replacement differently from a dictionary miss branches on this
    /// rather than guessing from which other fields are present.
    reason: &'static str,
    severity: &'static str,

    line: usize,
    column: usize,
    start: usize,
    end: usize,
    suggestions: Vec<String>,

    /// The form the word should have had, when the checker knows one: the right capitalization, a
    /// configured replacement, or the single correction a known misspelling has.
    /// Absent when only guesses are on offer.
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<String>,

    /// What the rest of the tree says, for a finding whose argument is a fact about the tree rather
    /// than about this line: how often the project writes the other spelling, and where it first
    /// does. Absent for every other kind of finding.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// One file that could not be checked, as it appears in the document.
#[derive(Debug, Serialize)]
struct JsonFailure {
    path: String,
    message: String,
}

/// The run's totals, as they appear in the document.
#[derive(Debug, Serialize)]
struct JsonSummary {
    files_checked: usize,
    files_with_findings: usize,
    findings: usize,
    files_failed: usize,
}

impl Reporter for JsonReporter {
    fn file(&mut self, _host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        if file.findings.is_empty() {
            return Ok(());
        }

        let index = &file.line_index;

        let findings = file
            .findings
            .iter()
            .map(|finding| {
                let span = finding.span();
                let location = index.locate(span.start);

                JsonFinding {
                    word: finding.word().to_owned(),
                    kind: finding.kind().name(),
                    reason: finding.reason().name(),
                    severity: "ordinary",
                    line: location.line,
                    column: location.column,
                    start: span.start,
                    end: span.end,
                    suggestions: finding.suggestions().map(str::to_owned).collect(),
                    expected: finding.expected().map(str::to_owned),
                    note: finding.note().map(str::to_owned),
                }
            })
            .collect();

        self.files.push(&JsonFile {
            path: file.path.as_str().to_owned(),
            findings,
        })
    }

    fn failure(&mut self, _host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        self.failures.push(&JsonFailure {
            path: path.as_str().to_owned(),
            message: message.to_owned(),
        })
    }

    fn finish(&mut self, host: &mut dyn Host, summary: Summary) -> io::Result<()> {
        let summary = JsonSummary {
            files_checked: summary.files_checked,
            files_with_findings: summary.files_with_findings,
            findings: summary.findings,
            files_failed: summary.files_failed,
        };
        let out = host.out();

        writeln!(out, "{{")?;
        writeln!(out, "  \"version\": 1,")?;
        writeln!(out, "  \"summary\": {{")?;
        writeln!(out, "    \"files_checked\": {},", summary.files_checked)?;
        writeln!(out, "    \"files_with_findings\": {},", summary.files_with_findings)?;
        writeln!(out, "    \"findings\": {},", summary.findings)?;
        writeln!(out, "    \"files_failed\": {}", summary.files_failed)?;
        writeln!(out, "  }},")?;
        write!(out, "  \"files\": ")?;
        self.files.write_array(out, 4)?;
        writeln!(out, ",")?;
        write!(out, "  \"failures\": ")?;
        self.failures.write_array(out, 4)?;
        writeln!(out)?;
        writeln!(out, "}}")
    }
}

#[cfg(test)]
mod tests {
    use super::JsonReporter;
    use crate::host::BufferHost;
    use crate::report::spool::{Operation, with_failure};
    use crate::report::{FileFindings, Finding, Reporter as _, Summary};
    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};
    use std::fs;
    use std::io;
    use tempfile::TempDir;

    fn finding() -> Finding {
        Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new("mispelled", Span::new(3, 12), &[String::from("misspelled")]),
        )
    }

    #[test]
    fn a_forbidden_term_is_reported_with_its_reason_and_no_suggestions() {
        let mut host = BufferHost::new();
        let mut reporter = JsonReporter::new();

        reporter
            .file(
                &mut host,
                &FileFindings::new(
                    Utf8Path::new("src/main.rs"),
                    "// master\n",
                    &[Finding::spelling(
                        SegmentKind::Comment,
                        Misspelling::forbidden("master", Span::new(3, 9)),
                    )],
                ),
            )
            .expect("written");
        reporter.finish(&mut host, Summary::default()).expect("written");

        let value: serde_json::Value = serde_json::from_str(host.output()).expect("valid JSON");
        let finding = &value["files"][0]["findings"][0];
        assert_eq!(finding["word"], "master");
        assert_eq!(finding["reason"], "forbidden");
        assert_eq!(finding["suggestions"].as_array().expect("array").len(), 0);
        assert!(finding["expected"].is_null(), "a forbidden term has no expected form: {finding}");
    }

    #[test]
    fn every_spill_failure_prevents_a_falsely_complete_json_document() {
        for operation in [
            Operation::CreateDirectory,
            Operation::CreateTemp,
            Operation::Write,
            Operation::Flush,
            Operation::Sync,
            Operation::Seek,
            Operation::Read,
        ] {
            let guard = TempDir::new().expect("temporary directory");
            let directory = Utf8PathBuf::from_path_buf(guard.path().join("spool")).expect("UTF-8 path");

            with_failure(directory.clone(), operation, || {
                let mut host = BufferHost::new();
                let mut reporter = JsonReporter::for_spool_failure(operation == Operation::Sync);
                let found = finding();
                let result = reporter.file(
                    &mut host,
                    &FileFindings::new(Utf8Path::new("src/main.rs"), "// mispelled\n", &[found]),
                );
                let error = match operation {
                    Operation::CreateDirectory | Operation::CreateTemp | Operation::Write => result.expect_err("spilling fails"),
                    _ => {
                        result.expect("spilled");
                        reporter.finish(&mut host, Summary::default()).expect_err("spool replay fails")
                    }
                };

                assert_eq!(error.kind(), io::ErrorKind::StorageFull);
                assert_eq!(error.to_string(), format!("injected {operation:?} failure"));
                assert!(host.output().is_empty() || serde_json::from_str::<serde_json::Value>(host.output()).is_err());
            });

            let entries = fs::read_dir(&directory)
                .map(|entries| entries.flatten().count())
                .unwrap_or_default();
            assert_eq!(entries, 0, "{operation:?} left a named spill file");
        }
    }
}
