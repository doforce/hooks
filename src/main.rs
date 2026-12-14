// hooksd: watch remote git branches, run commands when one moves.
// No third-party crates. See DESIGN.md.

mod cli;
mod config;
mod exec;
mod json;
mod probe;
mod state;

use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match cli::parse(args) {
        Ok(cli::Invocation::Help) => {
            print!("{}", cli::USAGE);
            ExitCode::SUCCESS
        }
        Ok(cli::Invocation::Version) => {
            println!("hooksd {}", VERSION);
            ExitCode::SUCCESS
        }
        Ok(cli::Invocation::Run(options)) => run(options),
        Err(message) => {
            eprintln!("hooksd: {}\n\n{}", message, cli::USAGE);
            ExitCode::from(2)
        }
    }
}

fn run(options: cli::Cli) -> ExitCode {
    let config = match config::load(&options.config) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("hooksd: {}", message);
            return ExitCode::from(2);
        }
    };

    if options.mode == cli::Mode::Check {
        for job in &config.jobs {
            println!(
                "{}: {} {} -> {} ({} command(s), poll {}s)",
                job.id,
                job.url,
                job.refname(),
                job.dir.display(),
                job.commands.len(),
                job.poll.as_secs()
            );
        }
        println!("config ok: {} job(s)", config.jobs.len());
        return ExitCode::SUCCESS;
    }

    eprintln!("hooksd: watch mode is not built yet");
    ExitCode::from(1)
}
