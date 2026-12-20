use clap::{Parser, Subcommand};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "huss", version, about = "Hot swap for Rust programs")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build the workspace here and run it, swapping the functions an edit changed (with `--release`
    /// or `--profile`, splits the build without hot-swap overhead and runs the binary directly)
    Run {
        /// What `cargo build` gets (`-p bot`, `--bin bot`, `--release`, `--features x`); what follows
        /// `--` goes to the program
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build the workspace with crate splitting (without running it; `--release` / `--profile`
    /// disables hot-swap instrumentation)
    Build {
        /// What `cargo build` gets (`--release`, `--profile server-release`, `-p bot`, `--locked`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Edit files of the program at random while it runs and say how many edits it takes without a
    /// restart (what follows `--` is what `huss run` gets)
    Verify {
        /// How many edits
        #[arg(short = 'n', long, default_value_t = 24)]
        count: usize,
        /// Which edits (the same number picks the same ones)
        #[arg(long, default_value_t = 7)]
        seed: u64,
        /// Where the sources are
        #[arg(long, default_value = ".")]
        root: std::path::PathBuf,
        /// Seconds to wait after the program starts
        #[arg(long, default_value_t = 8)]
        warmup: u64,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Say what share of the edits in the history of a repository a swap carries
    Report {
        /// The repository
        #[arg(default_value = ".")]
        repo: std::path::PathBuf,
        /// How many commits back
        #[arg(short = 'n', long, default_value_t = 300)]
        commits: usize,
        /// Run the cases in this directory (old.rs, new.rs, expect) instead of a history
        #[arg(long)]
        cases: Option<std::path::PathBuf>,
        /// Only the files under this path
        #[arg(long, default_value = "")]
        only: String,
        /// Every edit that ends in a restart, with the file and the reason
        #[arg(long)]
        list: bool,
    },
}

fn main() -> ExitCode {
    if let Some(code) = huss_core::replay::shim() {
        return code;
    }
    match Cli::parse().command {
        Command::Run { args } => match huss_core::hot::run(&args) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("huss: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Build { args } => match huss_core::hot::build_only(&args) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("huss: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Verify { count, seed, root, warmup, args } => {
            if huss_core::report::verify(&root, &args, count, seed, warmup) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Command::Report { repo, commits, only, cases, list } => {
            if let Some(dir) = cases {
                let (n, failed) = huss_core::report::cases(&dir);
                for f in &failed {
                    println!("FAIL {f}");
                }
                println!("{} of {n} cases as expected", n - failed.len());
                return if failed.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
            }
            let edits = huss_core::report::corpus(&repo, commits, &only);
            if list {
                for e in edits.iter().filter(|e| !e.verdict.swaps()) {
                    println!("{} {}  {}", e.commit, e.path, e.verdict.name());
                }
                println!();
            }
            huss_core::report::print(&edits);
            huss_core::report::print_by_crate(&edits);
            ExitCode::SUCCESS
        }
    }
}
