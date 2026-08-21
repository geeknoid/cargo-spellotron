use crate::host::Host;
use crate::persist;
use crate::report::{FileFindings, Format, Reporter, Summary};
use crate::{Error, IoOperation};
use camino::{Utf8Path, Utf8PathBuf};
use std::io;

pub(crate) struct ReportOutputs {
    reports: Vec<ReportOutput>,
}

struct ReportOutput {
    reporter: Box<dyn Reporter>,
    destination: Destination,
}

enum Destination {
    Console,
    File { path: Utf8PathBuf, contents: Vec<u8> },
}

impl ReportOutputs {
    pub(crate) const fn new() -> Self {
        Self { reports: Vec::new() }
    }

    pub(crate) fn console(&mut self, root: &Utf8Path) {
        self.reports.push(ReportOutput {
            reporter: Format::Text.reporter(root),
            destination: Destination::Console,
        });
    }

    pub(crate) fn github(&mut self, root: &Utf8Path) {
        self.reports.push(ReportOutput {
            reporter: Format::GitHub.reporter(root),
            destination: Destination::Console,
        });
    }

    pub(crate) fn file_report(&mut self, root: &Utf8Path, format: Format, path: Utf8PathBuf) {
        self.reports.push(ReportOutput {
            reporter: format.reporter(root),
            destination: Destination::File {
                path,
                contents: Vec::new(),
            },
        });
    }

    pub(crate) fn persist(&self) -> Result<(), Error> {
        for report in &self.reports {
            if let Destination::File { path, contents } = &report.destination {
                persist::replace(path, contents).map_err(|source| Error::Io {
                    operation: IoOperation::Replace,
                    path: path.clone(),
                    source,
                })?;
            }
        }

        Ok(())
    }
}

impl Reporter for ReportOutputs {
    fn file(&mut self, host: &mut dyn Host, file: &FileFindings<'_>) -> io::Result<()> {
        for report in &mut self.reports {
            match &mut report.destination {
                Destination::Console => report.reporter.file(host, file)?,
                Destination::File { contents, .. } => {
                    report.reporter.file(&mut BufferedHost::new(host, contents), file)?;
                }
            }
        }

        Ok(())
    }

    fn failure(&mut self, host: &mut dyn Host, path: &Utf8Path, message: &str) -> io::Result<()> {
        for report in &mut self.reports {
            match &mut report.destination {
                Destination::Console => report.reporter.failure(host, path, message)?,
                Destination::File { contents, .. } => {
                    report.reporter.failure(&mut BufferedHost::new(host, contents), path, message)?;
                }
            }
        }

        Ok(())
    }

    fn finish(&mut self, host: &mut dyn Host, summary: Summary) -> io::Result<()> {
        for report in &mut self.reports {
            match &mut report.destination {
                Destination::Console => report.reporter.finish(host, summary)?,
                Destination::File { contents, .. } => {
                    report.reporter.finish(&mut BufferedHost::new(host, contents), summary)?;
                }
            }
        }

        Ok(())
    }
}

struct BufferedHost<'a> {
    host: &'a mut dyn Host,
    contents: &'a mut Vec<u8>,
}

impl<'a> BufferedHost<'a> {
    fn new(host: &'a mut dyn Host, contents: &'a mut Vec<u8>) -> Self {
        Self { host, contents }
    }
}

impl Host for BufferedHost<'_> {
    fn out(&mut self) -> &mut dyn io::Write {
        self.contents
    }

    fn err(&mut self) -> &mut dyn io::Write {
        self.host.err()
    }

    fn terminal_width(&self) -> Option<usize> {
        None
    }

    fn use_color(&self) -> bool {
        false
    }

    fn ask(&mut self) -> io::Result<Option<String>> {
        self.host.ask()
    }

    fn choose(&mut self) -> io::Result<Option<String>> {
        self.host.choose()
    }
}
