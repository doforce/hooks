// hooksd: watch remote git branches, run commands when one moves.
// No third-party crates. See DESIGN.md.

mod checkout;
mod cli;
mod config;
mod daemon;
mod events;
mod exec;
mod json;
mod probe;
mod rotation;
mod state;
#[cfg(test)]
mod testutil;
mod value;
mod webhook;
mod yaml;

use daemon::WakeTable;
use std::fs::OpenOptions;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// Set by SIGTERM or SIGINT. Every loop reads it through the same atomic.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: i32) {
    STOP.store(true, Ordering::SeqCst);
}

// std has no signal API, so declare the two libc calls directly. No crate needed.
fn install_signal_handlers() {
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    let handler = on_signal as extern "C" fn(i32) as usize;
    unsafe {
        signal(SIGINT, handler);
        signal(SIGTERM, handler);
    }
}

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

    if let Err(message) = check_layout(&config) {
        eprintln!("hooksd: {}", message);
        return ExitCode::from(2);
    }

    if options.mode == cli::Mode::Check {
        report(&config);
        return ExitCode::SUCCESS;
    }

    if let Err(message) = lock_instance(&config.state_dir) {
        eprintln!("hooksd: {}", message);
        return ExitCode::from(1);
    }

    install_signal_handlers();
    // Foreground means the operator is watching, so echo every event to stderr.
    let engine = match daemon::Engine::new(&config, Arc::new(AtomicBool::new(false)), options.foreground) {
        Ok(engine) => Arc::new(engine),
        Err(e) => {
            eprintln!("hooksd: cannot prepare {}: {}", config.state_dir.display(), e);
            return ExitCode::from(1);
        }
    };
    // The signal handler flips the static; hand the engine a view that reads it.
    let stop = engine.stop_flag();
    let bridge_stop = stop.clone();
    thread::spawn(move || {
        while !STOP.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(50));
        }
        bridge_stop.store(true, Ordering::SeqCst);
    });
    engine.reap();
    engine.prune_logs(&retention(&config), config.keep_event_logs);

    let code = match options.mode.clone() {
        cli::Mode::Once => {
            for job in &config.jobs {
                let cycle = engine.cycle(job);
                let at = match &cycle.sha {
                    Some(sha) => format!(" at {}", &sha[..8.min(sha.len())]),
                    None => String::new(),
                };
                println!("{}: {:?}{}", job.id, cycle.action, at);
            }
            ExitCode::SUCCESS
        }
        cli::Mode::Watch => watch(&config, engine, None),
        cli::Mode::Serve(addr) => watch(&config, engine, Some(addr)),
        cli::Mode::Check => unreachable!("check returns above"),
    };
    code
}

// Per-job retention, falling back to the config defaults.
fn retention(config: &config::Config) -> Vec<rotation::JobRetention> {
    config
        .jobs
        .iter()
        .map(|job| rotation::JobRetention {
            id: job.id.clone(),
            keep_run_days: job.keep_run_logs.unwrap_or(config.keep_run_logs),
            keep_event_days: job.keep_event_logs,
        })
        .collect()
}

fn watch(config: &config::Config, engine: Arc<daemon::Engine>, addr: Option<String>) -> ExitCode {
    let stop = engine.stop_flag();
    let table: WakeTable = Arc::new(Mutex::new(Vec::new()));
    let mut loops = Vec::new();

    for job in &config.jobs {
        let (tx, rx) = mpsc::channel();
        table.lock().expect("wake table").push((job.id.clone(), tx));
        let engine = engine.clone();
        let job = job.clone();
        loops.push(thread::spawn(move || daemon::job_loop(job, engine, rx)));
    }
    eprintln!("hooksd: watching {} job(s)", config.jobs.len());

    let hint_table = table.clone();
    let on_hint: Arc<dyn Fn(&str) -> bool + Send + Sync> =
        Arc::new(move |id: &str| daemon::wake(&hint_table, id));

    let server = addr.map(|addr| {
        let stop = stop.clone();
        thread::spawn(move || {
            if let Err(e) = webhook::serve(&addr, stop, on_hint) {
                eprintln!("hooksd: webhook listener failed: {}", e);
                std::process::exit(1);
            }
        })
    });

    // Housekeeping loop: prune once a day, when the calendar date changes.
    let mut last_pruned = crate::events::day_stamp(crate::state::now());
    {
        let config = config.clone();
        let engine = engine.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let jobs_keep = retention(&config);
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_secs(30));
                let today = crate::events::day_stamp(crate::state::now());
                if today != last_pruned {
                    last_pruned = today.clone();
                    engine.prune_logs(&jobs_keep, config.keep_event_logs);
                }
            }
        });
    }

    // Wait for a signal. The loops notice the same flag and wind down on their own.
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
    }
    for handle in loops {
        let _ = handle.join();
    }
    if let Some(server) = server {
        let _ = server.join();
    }
    eprintln!("hooksd: stopped");
    ExitCode::SUCCESS
}

// One daemon per state directory. A second copy would run the same commands twice.
fn lock_instance(state_dir: &Path) -> Result<(), String> {
    let path = state_dir.join("hooksd.lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {}", path.display(), e))?;
    match file.try_lock() {
        Ok(()) => {
            // Hold the lock for the life of the process. Leaking the handle is the
            // simplest way to say so; the kernel releases it on exit either way.
            std::mem::forget(file);
            Ok(())
        }
        Err(_) => Err(format!(
            "another hooksd is already running with state in {}, stop it first",
            state_dir.display()
        )),
    }
}

fn check_layout(config: &config::Config) -> Result<(), String> {
    for job in &config.jobs {
        if !job.dir.is_dir() {
            return Err(format!(
                "{}: directory {} does not exist or is not a directory",
                job.id,
                job.dir.display()
            ));
        }
        if !job.dir.is_absolute() {
            return Err(format!("{}: directory {} must be absolute", job.id, job.dir.display()));
        }
        if let config::Sync::Checkout { .. } = job.sync {
            if !job.dir.join(".git").exists() {
                // Checkout initialises a repository, so an empty directory is fine.
                // A directory full of someone's files is not.
                let empty = std::fs::read_dir(&job.dir)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if !empty {
                    return Err(format!(
                        "{}: {} is not empty and is not a git repository, refusing to sync into it",
                        job.id,
                        job.dir.display()
                    ));
                }
            }
        }
    }
    check_no_overlap(config)?;
    Ok(())
}

// Two jobs sharing a directory would see each other's writes and interleave.
fn check_no_overlap(config: &config::Config) -> Result<(), String> {
    for (index, job) in config.jobs.iter().enumerate() {
        for other in config.jobs.iter().skip(index + 1) {
            if job.dir == other.dir {
                return Err(format!(
                    "{}: and {}: both use {}, give each job its own directory",
                    job.id,
                    other.id,
                    job.dir.display()
                ));
            }
        }
    }
    Ok(())
}

fn report(config: &config::Config) {
    for job in &config.jobs {
        let sync = match job.sync {
            config::Sync::Run => "run",
            config::Sync::Checkout { clean: true } => "checkout+clean",
            config::Sync::Checkout { clean: false } => "checkout",
        };
        println!(
            "{}: {} {} [{}] -> {} ({} command(s), poll {}s, retry {}s, attempts {})",
            job.id,
            job.url,
            job.refname(),
            sync,
            job.dir.display(),
            job.commands.len(),
            job.poll.as_secs(),
            job.retry.as_secs(),
            job.max_attempts
        );
    }
    println!("config ok: {} job(s)", config.jobs.len());
    println!("state: {}", config.state_dir.display());
    println!("logs:  {}", config.log_dir.display());
}
