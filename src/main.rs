mod config;
mod delivery;
mod edited;
mod edits;
mod immich;
mod journal;
mod media;

use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let started = Instant::now();
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (path, apply) = match args.as_slice() {
        [flag, path] if flag == "--config" => (path, false),
        [flag, path, mode] if flag == "--config" && mode == "--dry-run" => (path, false),
        [flag, path, mode] if flag == "--config" && mode == "--apply" => (path, true),
        _ => {
            eprintln!("Usage: immich-partner-sync --config <file> [--dry-run|--apply]");
            return ExitCode::from(2);
        }
    };
    let config = match config::Config::load(Path::new(path)) {
        Ok(config) => config,
        Err(reason) => {
            eprintln!("config: {reason}");
            return ExitCode::from(2);
        }
    };
    let journal = if apply {
        let Some(path) = config
            .journal_path
            .as_deref()
            .filter(|path| path.is_absolute())
        else {
            eprintln!("config: --apply requires an absolute journal_path");
            return ExitCode::from(2);
        };
        match journal::Journal::open(path, &config) {
            Ok(journal) => Some(journal),
            Err(reason) => {
                eprintln!("journal: {reason}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    match delivery::run(&config, journal.as_ref(), started) {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}
