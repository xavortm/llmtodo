//! Stored files.

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::Subcommand;

use crate::{App, CliError, CliResult};

#[derive(Subcommand)]
pub enum FileCmd {
    /// Save a stored file. Without --output it writes the raw bytes to
    /// stdout, which must then be a pipe or a file, not a terminal.
    Get {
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
            let bytes = c.file(&hash).await?;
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
    fn raw_bytes_never_go_to_a_terminal() {
        assert!(matches!(
            check_stdout(&None, true),
            Err(CliError::Usage(m)) if m.contains("-o <path>")
        ));
        assert!(check_stdout(&None, false).is_ok(), "a pipe is fine");
        assert!(check_stdout(&Some("x.png".into()), true).is_ok());
    }
}
