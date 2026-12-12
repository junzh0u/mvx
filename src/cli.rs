//! Command-line front end shared by the `mvx` and `cpx` binaries.

use crate::{Cancelled, Ctx, FAIL_MARK, MoveOrCopy, ctrlc_flag, init_logging, run_batch};
use clap::{CommandFactory, FromArgMatches, Parser};
use colored::Colorize;
use std::io::IsTerminal;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(version, long_about = None)]
struct Cli {
    #[command(flatten)]
    verbosity: clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>,

    /// Overwrite existing files
    #[arg(short = 'f', long)]
    force: bool,

    /// Show what would be done without actually doing it
    #[arg(short = 'n', long, env = "MODE_DRY_RUN", value_parser = clap::builder::FalseyValueParser::new())]
    dry_run: bool,

    /// Paths to move or copy from
    #[arg(required = true)]
    srcs: Vec<PathBuf>,

    /// Path to move, copy or merge to
    dest: PathBuf,
}

/// Run `mvx` (for [`MoveOrCopy::Move`]) or `cpx` (for [`MoveOrCopy::Copy`]) on the
/// process's arguments, then exit: 0 on success, 1 on error, 130 after Ctrl-C.
pub fn main(moc: MoveOrCopy) -> ! {
    let (name, about, srcs_help, dest_help) = match moc {
        MoveOrCopy::Move => (
            "mvx",
            "Enhanced file and directory move utility with progress bars and cross-device support",
            "Paths to move from",
            "Path to move or merge to",
        ),
        MoveOrCopy::Copy => (
            "cpx",
            "Enhanced file and directory copy utility with progress bars and cross-device support",
            "Paths to copy from",
            "Path to copy or merge to",
        ),
    };
    let matches = Cli::command()
        .name(name)
        .about(about)
        .mut_arg("srcs", |arg| arg.help(srcs_help))
        .mut_arg("dest", |arg| arg.help(dest_help))
        .get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    color_by_stderr();
    let mp = init_logging(cli.verbosity.log_level_filter());
    log::trace!("{cli:?}");
    let ctrlc = ctrlc_flag().unwrap_or_else(|e| fail(&e));

    let ctx = Ctx {
        moc,
        force: cli.force,
        dry_run: cli.dry_run,
        batch_size: cli.srcs.len(),
        mp: &mp,
        ctrlc: &ctrlc,
    };
    match run_batch(&cli.srcs, &cli.dest, &ctx) {
        Ok(()) => std::process::exit(0),
        // The cancellation was already reported where it happened.
        Err(e) if e.chain().any(<dyn std::error::Error>::is::<Cancelled>) => {
            std::process::exit(130)
        }
        Err(e) => fail(&e),
    }
}

/// Decide on color by whether stderr is a terminal, since all colored output goes there;
/// `colored` would check stdout. `CLICOLOR_FORCE`, `NO_COLOR` and `CLICOLOR=0` keep
/// their usual meaning.
fn color_by_stderr() {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0");
    let unset_or_on = |name| std::env::var_os(name).is_none_or(|v| v != "0");
    let color = set("CLICOLOR_FORCE")
        || (std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
            && unset_or_on("CLICOLOR")
            && std::io::stderr().is_terminal());
    colored::control::set_override(color);
}

fn fail(e: &anyhow::Error) -> ! {
    eprintln!("{} {e:?}", FAIL_MARK.red().bold());
    std::process::exit(1)
}
