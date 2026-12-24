use std::process::ExitCode;

use clap::Parser;
use cljember::cli::{Cli, EXIT_OK, EXIT_SYNTAX, error_kind, run};
use cljember::output::error_json;

/// Whether the raw arguments select JSON output (the default) rather than `text` / `table`.
fn wants_json(args: &[String]) -> bool {
    let mut format = "json";
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("--output=") {
            format = v;
        } else if a == "--output"
            && let Some(v) = it.next()
        {
            format = v;
        }
    }
    format == "json"
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            let is_help_or_version = matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            if is_help_or_version {
                let _ = err.print();
                return ExitCode::from(EXIT_OK as u8);
            }
            let args: Vec<String> = std::env::args().skip(1).collect();
            if wants_json(&args) {
                let rendered = err.render().to_string();
                let first = rendered.lines().next().unwrap_or("invalid arguments");
                println!(
                    "{}",
                    error_json(
                        error_kind(EXIT_SYNTAX),
                        EXIT_SYNTAX,
                        first.trim_start_matches("error: ")
                    )
                );
            } else {
                let _ = err.print();
            }
            return ExitCode::from(EXIT_SYNTAX as u8);
        }
    };
    ExitCode::from(run(cli) as u8)
}
