use crate::terminal::Terminal;
use cargo_spellotron_lib::commands;
use std::env;
use std::process::ExitCode;

pub fn run() -> ExitCode {
    let mut host = Terminal::new();
    let code = commands::main(&mut host, env::args_os());

    final_code(code, host.flush().is_ok())
}

const fn final_code(code: ExitCode, flushed: bool) -> ExitCode {
    if flushed { code } else { ExitCode::FAILURE }
}

#[cfg(test)]
mod tests {
    use super::final_code;
    use std::process::ExitCode;

    #[test]
    fn a_flush_failure_overrides_a_successful_command() {
        assert_eq!(final_code(ExitCode::SUCCESS, false), ExitCode::FAILURE);
        assert_eq!(final_code(ExitCode::SUCCESS, true), ExitCode::SUCCESS);
    }
}
