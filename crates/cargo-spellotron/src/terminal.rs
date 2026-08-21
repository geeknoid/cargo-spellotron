//! The real world the binary runs in.

use cargo_spellotron_lib::host::Host;
use crossterm::ExecutableCommand as _;
use crossterm::cursor::{Hide, Show};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::env;
use std::io::{self, BufWriter, IsTerminal as _, Read as _, Write};
use terminal_size::{Height, Width, terminal_size};

/// The real world: the process's own streams, and whatever terminal is attached to them.
pub struct Terminal {
    out: Output,
    err: io::Stderr,
    input: io::Stdin,
    width: Option<usize>,
    color: bool,
}

/// Stdout that is block-buffered when the output is not a terminal and line-passed when it is.
///
/// Interactive prompts must reach the terminal immediately, so a terminal gets the bare handle.
/// Redirected and piped output batches small writes into larger ones, reducing the syscall count
/// on large finding sets without changing the bytes produced.
enum Output {
    Direct(io::Stdout),
    Buffered(BufWriter<io::Stdout>),
}

impl Output {
    const fn is_terminal(&self) -> bool {
        matches!(self, Self::Direct(_))
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Direct(out) => out.write(buf),
            Self::Buffered(out) => out.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Direct(out) => out.flush(),
            Self::Buffered(out) => out.flush(),
        }
    }
}

impl Terminal {
    /// Inspects the environment once, so that every later decision is consistent.
    pub fn new() -> Self {
        let raw = io::stdout();
        let is_terminal = raw.is_terminal();

        Self {
            width: if is_terminal { terminal_width() } else { None },
            color: is_terminal && !no_color(),
            out: if is_terminal {
                Output::Direct(raw)
            } else {
                Output::Buffered(BufWriter::new(raw))
            },
            err: io::stderr(),
            input: io::stdin(),
        }
    }

    /// Pushes out anything still buffered.
    ///
    /// Done explicitly rather than left to a destructor, because a flush that fails while the
    /// process is exiting is silently discarded, and losing the last line of a report is exactly
    /// the sort of thing nobody manages to reproduce.
    pub fn flush(&mut self) -> io::Result<()> {
        flush_streams(&mut self.out, &mut self.err)
    }
}

fn flush_streams(out: &mut dyn Write, err: &mut dyn Write) -> io::Result<()> {
    let out_result = out.flush();
    let err_result = err.flush();

    out_result.and(err_result)
}

impl Host for Terminal {
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }

    fn terminal_width(&self) -> Option<usize> {
        self.width
    }

    fn use_color(&self) -> bool {
        self.color
    }

    fn ask(&mut self) -> io::Result<Option<String>> {
        // Whatever is about to be read was prompted for, and the prompt is still sitting in the
        // output buffer if it did not end in a newline, which is exactly how a prompt is written.
        self.out.flush()?;

        if !self.input.is_terminal() {
            return Ok(None);
        }

        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            return Ok(None);
        }

        Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
    }

    fn choose(&mut self) -> io::Result<Option<String>> {
        self.out.flush()?;

        if !self.input.is_terminal() {
            return Ok(None);
        }

        let input_mode = InputMode::enter(self.out.is_terminal())?;
        let mut byte = [0_u8; 1];
        let choice = match self.input.read_exact(&mut byte) {
            Ok(()) => match byte[0] {
                3 | 4 | 27 => None,
                b'\r' | b'\n' => Some(String::new()),
                byte if byte.is_ascii_graphic() => Some(char::from(byte).to_string()),
                _ => Some(String::new()),
            },
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => None,
            Err(error) => {
                drop(input_mode);
                return Err(error);
            }
        };
        drop(input_mode);

        Ok(choice)
    }
}

struct InputMode {
    cursor_hidden: bool,
}

impl InputMode {
    fn enter(hide_cursor: bool) -> io::Result<Self> {
        enable_raw_mode()?;

        if hide_cursor {
            let mut output = io::stdout();
            if let Err(error) = output.execute(Hide) {
                let _ignored = disable_raw_mode();
                return Err(error);
            }
        }

        Ok(Self {
            cursor_hidden: hide_cursor,
        })
    }
}

impl Drop for InputMode {
    fn drop(&mut self) {
        let _ignored = disable_raw_mode();
        if self.cursor_hidden {
            let _ignored = io::stdout().execute(Show);
        }
    }
}

/// How wide the attached terminal is, if there is one.
fn terminal_width() -> Option<usize> {
    width_of(terminal_size())
}

fn width_of(size: Option<(Width, Height)>) -> Option<usize> {
    size.map(|(Width(width), _)| usize::from(width))
}

/// Whether the environment asks for color to be left off.
///
/// Honors the `NO_COLOR` convention, and the `TERM=dumb` that terminals without capabilities
/// still set. Both are things people set once and expect every tool to respect.
fn no_color() -> bool {
    env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) || env::var("TERM").is_ok_and(|term| term == "dumb")
}

#[cfg(test)]
mod tests {
    use super::{Terminal, flush_streams, width_of};
    use cargo_spellotron_lib::host::Host as _;
    use std::io::{self, Write};
    use terminal_size::{Height, Width};

    // The test harness captures the process's streams, so there is no terminal on the far end of
    // any of them. That is the only world a unit test here can be in; the other one is covered by
    // `tests/terminal.rs`, which attaches a real one.

    #[test]
    fn a_process_with_no_terminal_reports_no_width_and_no_color() {
        let terminal = Terminal::new();

        assert_eq!(terminal.terminal_width(), None);
        assert!(!terminal.use_color());
    }

    #[test]
    fn terminal_dimensions_are_reported_as_a_plain_width() {
        assert_eq!(width_of(Some((Width(120), Height(40)))), Some(120));
    }

    struct FlushFails;

    impl Write for FlushFails {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "injected flush failure"))
        }
    }

    #[test]
    fn a_final_flush_failure_is_observable_on_either_stream() {
        let mut broken = FlushFails;
        let mut sound = io::sink();

        broken.write_all(b"accepted before the flush").expect("writes succeed");
        assert_eq!(
            flush_streams(&mut broken, &mut sound).expect_err("stdout flush fails").kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            flush_streams(&mut sound, &mut broken).expect_err("stderr flush fails").kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
