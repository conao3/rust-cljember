use std::process::ExitCode;

use clap::Parser;
use cljember::cli::{Cli, EXIT_OK, EXIT_SYNTAX, run};

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            let is_help_or_version = matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            let _ = err.print();
            return ExitCode::from(if is_help_or_version {
                EXIT_OK as u8
            } else {
                EXIT_SYNTAX as u8
            });
        }
    };
    ExitCode::from(run(cli) as u8)
}
