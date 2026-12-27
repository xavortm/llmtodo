//! Stored files.

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::Subcommand;

use crate::{App, CliError, CliResult};

#[derive(Subcommand)]
pub enum FileCmd {
    /// Save a stored file, such as an image in a description. Without
    /// --output it writes the raw bytes to stdout, which must then be a pipe
    /// or a file, not a terminal.
    Get {
        /// The file's hash, or its address, such as `/v1/files/<hash>`.
        hash: String,
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
}

/// A stored file may hold terminal escapes, and any agent can store one,
/// so its raw bytes never go to a terminal (LLM-876).
fn check_stdout(output: &Option<PathBuf>, terminal: bool) -> CliResult<()> {
    if output.is_none() && terminal {
        return Err(CliError::Usage(
            "stdout is a terminal, and a stored file may hold terminal escapes: pass -o <path>, or pipe the output".into(),
        ));
    }
    Ok(())
}

/// The hash in a stored file's address, as a description or an attachment
/// holds it, or `address` itself.
fn hash_of(address: &str) -> &str {
    let address = address.trim();
    address
        .rsplit_once(llmtodo_core::images::FILES_PATH)
        .map_or(address, |(_, hash)| hash)
}

pub async fn run(app: &App, cmd: FileCmd) -> CliResult {
    match cmd {
        FileCmd::Get { hash, output } => {
            if hash.trim().is_empty() {
                return Err(CliError::Usage(
                    "the file hash is empty; pass the hash of a stored file".into(),
                ));
            }
            check_stdout(&output, std::io::stdout().is_terminal())?;
            let c = app.client().await?;
            let bytes = c.file(hash_of(&hash)).await?;
            match output {
                Some(p) => std::fs::write(&p, &bytes)?,
                None => std::io::Write::write_all(&mut std::io::stdout(), &bytes)?,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_named_by_hash_or_address() {
        assert_eq!(hash_of("0f3a"), "0f3a");
        assert_eq!(hash_of(" /v1/files/0f3a "), "0f3a");
        assert_eq!(hash_of("http://127.0.0.1:7878/v1/files/0f3a"), "0f3a");
    }

    #[test]
    fn raw_bytes_never_go_to_a_terminal() {
        assert!(matches!(
            check_stdout(&None, true),
            Err(CliError::Usage(m)) if m.contains("-o <path>")
        ));
        assert!(check_stdout(&None, false).is_ok(), "a pipe is fine");
        assert!(check_stdout(&Some("x.png".into()), true).is_ok());
    }
}
