//! Built-in seed inspection, diff, and update dispatch (`my-skills seed`).

use std::process::ExitCode;

use crate::cli::{SeedAction, SeedArgs};

pub fn run(args: &SeedArgs) -> ExitCode {
    match &args.action {
        SeedAction::Status(_) | SeedAction::Diff(_) => {
            super::config_error("seed status/diff not yet implemented")
        }
        SeedAction::Update(update) => super::seed_update::run(update),
    }
}
