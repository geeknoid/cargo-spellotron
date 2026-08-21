use crate::Error;
use crate::commands::{CommonArgs, Outcome};
use crate::host::Host;
use crate::sanitize;
use crate::workspace::Workspace;

/// Runs the language server, speaking the protocol over standard input and output.
///
/// The server ships inside the same binary as the command line tool rather than as a second
/// executable, so that installing the tool installs the editor integration and the two can never
/// be different versions of each other. It is also why the editor and CI agree about a word: they
/// are the same checker reading the same configuration file.
///
/// # Errors
///
/// Fails if the configuration cannot be read, or if the connection to the editor breaks in a way
/// the protocol cannot recover from.
pub(crate) fn run(host: &mut dyn Host, common: &CommonArgs) -> Result<Outcome, Error> {
    let workspace = Workspace::new(common)?;
    let root = workspace.root().to_owned();

    // Progress goes to the error stream: standard output is the protocol channel, and a stray
    // byte on it desynchronizes the session.
    let _ = writeln!(
        host.err(),
        "spellotron: language server starting in {}",
        sanitize::present(root.as_str(), false)
    );

    let (connection, io) = lsp_server::Connection::stdio();

    let mut server = cargo_spellotron_lsp::Server::new(workspace);

    let _params = server.initialize(&connection).map_err(|error| Error::Setting {
        key: String::from("lsp"),
        detail: format!("the editor's initialization could not be understood: {error}"),
    })?;

    let outcome = server.serve(&connection).map_err(|error| Error::Setting {
        key: String::from("lsp"),
        detail: error.to_string(),
    });

    // The writing thread runs until nothing can send to it any more, so the connection has to go
    // before the join and not after it: holding it keeps a sender alive, the join waits forever,
    // and the editor is left with a process it thought it had closed. The error from `serve` is
    // held over the drop rather than returned through `?` for the same reason.
    drop(connection);

    outcome?;

    io.join().map_err(|error| Error::Setting {
        key: String::from("lsp"),
        detail: format!("the connection to the editor did not close cleanly: {error:?}"),
    })?;

    Ok(Outcome::Success)
}
