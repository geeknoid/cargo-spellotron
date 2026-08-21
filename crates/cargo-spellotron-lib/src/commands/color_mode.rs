use crate::host::Host;
use clap::ValueEnum;
use std::ffi::{OsStr, OsString};
use std::io;

/// When terminal styling should be used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorMode {
    /// Always use colors.
    Always,

    /// Never use colors.
    Never,

    /// Use colors when output is connected to a capable terminal.
    #[default]
    Auto,
}

impl ColorMode {
    pub(crate) fn requested(args: &[OsString]) -> Self {
        let mut arguments = args.iter().map(OsString::as_os_str);
        while let Some(argument) = arguments.next() {
            if argument == "--" {
                break;
            }
            if argument == "--color" {
                return arguments.next().and_then(Self::parse).unwrap_or_default();
            }
            if let Some(value) = argument.to_str().and_then(|argument| argument.strip_prefix("--color=")) {
                return Self::parse(OsStr::new(value)).unwrap_or_default();
            }
        }

        Self::default()
    }

    pub(crate) const fn enabled(self, detected: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => detected,
        }
    }

    fn parse(value: &OsStr) -> Option<Self> {
        match value.to_str() {
            Some("always") => Some(Self::Always),
            Some("never") => Some(Self::Never),
            Some("auto") => Some(Self::Auto),
            _ => None,
        }
    }
}

pub(crate) struct ColorHost<'a> {
    host: &'a mut dyn Host,
    color: bool,
}

impl<'a> ColorHost<'a> {
    pub(crate) fn new(host: &'a mut dyn Host, mode: ColorMode) -> Self {
        let color = mode.enabled(host.use_color());
        Self { host, color }
    }
}

impl Host for ColorHost<'_> {
    fn out(&mut self) -> &mut dyn io::Write {
        self.host.out()
    }

    fn err(&mut self) -> &mut dyn io::Write {
        self.host.err()
    }

    fn terminal_width(&self) -> Option<usize> {
        self.host.terminal_width()
    }

    fn use_color(&self) -> bool {
        self.color
    }

    fn ask(&mut self) -> io::Result<Option<String>> {
        self.host.ask()
    }

    fn choose(&mut self) -> io::Result<Option<String>> {
        self.host.choose()
    }
}

#[cfg(test)]
mod tests {
    use super::{ColorHost, ColorMode};
    use crate::host::{BufferHost, Host as _};

    #[test]
    fn explicit_modes_override_terminal_detection() {
        assert!(ColorHost::new(&mut BufferHost::new(), ColorMode::Always).use_color());
        assert!(!ColorHost::new(&mut BufferHost::new().with_color(true), ColorMode::Never).use_color());
    }

    #[test]
    fn automatic_mode_preserves_terminal_detection() {
        assert!(!ColorHost::new(&mut BufferHost::new(), ColorMode::Auto).use_color());
        assert!(ColorHost::new(&mut BufferHost::new().with_color(true), ColorMode::Auto).use_color());
    }
}
