//! Safe built-in seed update (`my-skills seed update`).

use std::process::ExitCode;

use crate::cli::SeedUpdateArgs;

pub fn run(_args: &SeedUpdateArgs) -> ExitCode {
    super::config_error("seed update not yet implemented")
}
