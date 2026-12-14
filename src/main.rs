// hooksd: watch remote git branches, run commands when one moves.
// No third-party crates. See AGENTS.md.

mod checkout;
mod cli;
mod clientip;
mod config;
mod daemon;
mod events;
mod exec;
mod json;
mod probe;
mod rotation;
mod sha256;
mod state;
#[cfg(test)]
mod testutil;
mod value;
mod wake;
mod webhook;
mod yaml;

use daemon::WakeTable;
use std::fs::OpenOptions;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use wake::Stop;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// How often housekeeping looks at the calendar. A day boundary is not worth a
// timer per second, and the worst case is that yesterday's logs survive a few
// more hours than the retention says.
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(3600);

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

    let secret = match config::webhook_secret_for(
        &config.jobs,
        std::env::var(config::SECRET_ENV).ok(),
    ) {
        Ok(secret) => secret,
        Err(message) => {
            eprintln!("hooksd: {}", message);
            return ExitCode::from(2);
        }
    };

    if options.mode == cli::Mode::Check {
        report(&config);
        return ExitCode::SUCCESS;
    }

    if options.mode == cli::Mode::Watch
        && config.jobs.iter().any(|job| job.mode == config::Mode::Webhook)
    {
        eprintln!(
            "hooksd: config has webhook-mode job(s); start with \"serve [addr]\" so they can receive webhooks"
        );
        return ExitCode::from(2);
    }

    if let Err(message) = lock_instance(&config.state_dir) {
        eprintln!("hooksd: {}", message);
        return ExitCode::from(1);
    }

    // One stop event, built before any signal can arrive. with_wake gives the
    // signal handler a pipe to write to, which is the only thing a handler is
    // allowed to do.
    let stop = match Stop::with_wake() {
        Ok(stop) => stop,
        Err(e) => {
            eprintln!("hooksd: cannot create the wake pipe: {}", e);
            return ExitCode::from(1);
        }
    };
    wake::install_signal_handlers(&stop);
    // Foreground means the operator is watching, so echo every event to stderr.
    let engine = match daemon::Engine::new(&config, stop.clone(), options.foreground) {
        Ok(engine) => Arc::new(engine),
        Err(e) => {
            eprintln!("hooksd: cannot prepare {}: {}", config.state_dir.display(), e);
            return ExitCode::from(1);
        }
    };
    // The handler writes one byte; this thread turns it into a stop and wakes
    // every condvar waiter at once. It never returns, so it is detached.
    let signal_stop = stop.clone();
    thread::spawn(move || signal_stop.wait_for_signal());
    engine.reap();
    engine.prune_logs(&retention(&config), config.keep_event_logs);

    let code = match options.mode.clone() {
        cli::Mode::Once => {
            for job in &config.jobs {
                if job.mode == config::Mode::Webhook {
                    println!("{}: skipped (webhook mode)", job.id);
                    continue;
                }
                let cycle = engine.cycle(job);
                let at = match &cycle.sha {
                    Some(sha) => format!(" at {}", &sha[..8.min(sha.len())]),
                    None => String::new(),
                };
                println!("{}: {:?}{}", job.id, cycle.action, at);
            }
            ExitCode::SUCCESS
        }
        cli::Mode::Watch => watch(&config, engine, None, None),
        cli::Mode::Serve(addr) => watch(&config, engine, Some(addr), secret),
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

fn watch(
    config: &config::Config,
    engine: Arc<daemon::Engine>,
    addr: Option<String>,
    secret: Option<String>,
) -> ExitCode {
    let stop = engine.stop_flag();
    let table: WakeTable = Arc::new(Mutex::new(Vec::new()));
    let mut loops = Vec::new();
    let mut poll_jobs = 0usize;
    let mut webhook_jobs = 0usize;

    for job in &config.jobs {
        match job.mode {
            config::Mode::Poll => {
                poll_jobs += 1;
                let engine = engine.clone();
                let job = job.clone();
                loops.push(thread::spawn(move || daemon::job_loop(job, engine)));
            }
            config::Mode::Webhook => {
                webhook_jobs += 1;
                let (tx, rx) = mpsc::channel();
                table.lock().expect("wake table").push((job.id.clone(), tx));
                let engine = engine.clone();
                let job = job.clone();
                loops.push(thread::spawn(move || daemon::webhook_loop(job, engine, rx)));
            }
        }
    }
    eprintln!(
        "hooksd: watching {} job(s) ({} poll, {} webhook)",
        config.jobs.len(),
        poll_jobs,
        webhook_jobs
    );

    let hint_table = table.clone();
    let on_hint: Arc<dyn Fn(&str) -> bool + Send + Sync> =
        Arc::new(move |id: &str| daemon::wake(&hint_table, id));

    let trusted = config.webhook_trusted_proxies.clone();
    let server = addr.map(|addr| {
        let stop = stop.clone();
        let secret = secret.unwrap_or_default();
        thread::spawn(move || {
            if let Err(e) = webhook::serve(&addr, stop, secret, trusted, on_hint) {
                eprintln!("hooksd: webhook listener failed: {}", e);
                std::process::exit(1);
            }
        })
    });

    // Housekeeping loop: prune once a day, when the calendar date changes. It
    // sleeps on the stop event rather than on a clock, so it costs nothing until
    // the hour is up or a shutdown arrives.
    let mut last_pruned = crate::events::day_stamp(crate::state::now());
    {
        let config = config.clone();
        let engine = engine.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let jobs_keep = retention(&config);
            loop {
                let seen = stop.epoch();
                let (stopped, _) = stop.wait_change(seen, Instant::now() + HOUSEKEEPING_INTERVAL);
                if stopped {
                    return;
                }
                let today = crate::events::day_stamp(crate::state::now());
                if today != last_pruned {
                    last_pruned = today.clone();
                    engine.prune_logs(&jobs_keep, config.keep_event_logs);
                }
            }
        });
    }

    // The stop event wakes the poll loops and the listener. A webhook loop is
    // blocked on its channel, which the stop event cannot reach, so send it the
    // one message that makes it look at the flag.
    stop.wait();
    daemon::wake_all(&table);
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
        // Absolute first: "rel must be absolute" is the real complaint, while
        // "rel does not exist" sends the reader looking in the wrong place. The
        // config loader normalises paths already, so this is a guard for configs
        // built in code rather than a case a user can reach through the file.
        if !job.dir.is_absolute() {
            return Err(format!("{}: directory {} must be absolute", job.id, job.dir.display()));
        }
        if !job.dir.is_dir() {
            return Err(format!(
                "{}: directory {} does not exist or is not a directory",
                job.id,
                job.dir.display()
            ));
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
    check_clean_scope(config)?;
    Ok(())
}

// A sync: "checkout" with clean runs "git clean -qxdf" in the job directory,
// which deletes every file git does not track, ignored ones included. If the
// state or log directory sits inside that job's directory it is deleted before
// the run starts: the runner writes its script into state_dir and then cannot
// find it, and the event log keeps writing to a file that is no longer linked.
// Refusing is clearer than a daemon that runs once and then wedges.
fn check_clean_scope(config: &config::Config) -> Result<(), String> {
    for job in &config.jobs {
        let clean = matches!(job.sync, config::Sync::Checkout { clean: true });
        if !clean {
            continue;
        }
        for (name, dir) in [("state_dir", &config.state_dir), ("log_dir", &config.log_dir)] {
            if inside(dir, &job.dir) {
                return Err(format!(
                    "{}: clean deletes every untracked file under {}, and {} is inside it; \
                     move {} outside that directory or drop clean",
                    job.id,
                    job.dir.display(),
                    name,
                    name
                ));
            }
        }
    }
    Ok(())
}

// True when inner is outer or sits below it. Compared as written first, then
// after resolving symlinks so a link cannot hide the overlap.
fn inside(inner: &Path, outer: &Path) -> bool {
    if inner.starts_with(outer) {
        return true;
    }
    match (resolve(inner), resolve(outer)) {
        (Some(a), Some(b)) => a.starts_with(&b),
        _ => false,
    }
}

// canonicalize, but for paths that do not exist yet: resolve the longest
// existing ancestor and append the rest. state_dir is often created later, so a
// plain canonicalize would refuse to answer.
fn resolve(path: &Path) -> Option<std::path::PathBuf> {
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(current) {
            let mut out = resolved;
            for part in missing.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name);
                current = parent;
            }
            _ => return None,
        }
    }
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
        let trigger = match job.mode {
            config::Mode::Poll => format!(
                "mode poll, poll {}s, retry {}s",
                job.poll.as_secs(),
                job.retry.as_secs()
            ),
            config::Mode::Webhook => "mode webhook".to_string(),
        };
        println!(
            "{}: {} {} [{}] -> {} ({} command(s), {}, attempts {})",
            job.id,
            job.url,
            job.refname(),
            sync,
            job.dir.display(),
            job.commands.len(),
            trigger,
            job.max_attempts
        );
    }
    println!("config ok: {} job(s)", config.jobs.len());
    println!("state: {}", config.state_dir.display());
    println!("logs:  {}", config.log_dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Job, Sync};
    use std::path::PathBuf;

    fn job_at(id: &str, dir: &Path) -> Job {
        Job {
            id: id.to_string(),
            url: "git@example.com:me/thing.git".to_string(),
            branch: "main".to_string(),
            dir: dir.to_path_buf(),
            sync: Sync::Run,
            mode: config::Mode::Poll,
            commands: vec!["true".to_string()],
            poll: std::time::Duration::from_secs(60),
            timeout: std::time::Duration::from_secs(1800),
            retry: std::time::Duration::from_secs(30),
            max_attempts: 5,
            keep_run_logs: None,
            keep_event_logs: None,
        }
    }

    fn config_with(state_dir: PathBuf, job_dir: PathBuf, clean: bool) -> config::Config {
        let mut job = job_at("self", &job_dir);
        job.sync = Sync::Checkout { clean };
        config::Config {
            log_dir: state_dir.join("logs"),
            state_dir,
            keep_run_logs: 30,
            keep_event_logs: 90,
            webhook_trusted_proxies: Vec::new(),
            jobs: vec![job],
        }
    }

    // The checkouts in these tests are real git repositories, because
    // check_layout refuses a non-empty directory that is not one.
    fn git_checkout(dir: &Path) {
        std::fs::create_dir_all(dir).expect("dir");
        let status = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(status.success(), "git init");
    }

    #[test]
    fn clean_refuses_a_state_dir_inside_the_job_directory() {
        let base = crate::testutil::scratch("layout-clean-inside");
        let dir = base.join("site");
        git_checkout(&dir);
        let config = config_with(dir.join(".hooksd"), dir.clone(), true);
        let message = check_layout(&config).expect_err("must refuse");
        assert!(message.contains("state_dir is inside it"), "{}", message);
    }

    #[test]
    fn clean_refuses_a_log_dir_inside_the_job_directory() {
        let base = crate::testutil::scratch("layout-clean-log");
        let dir = base.join("site");
        git_checkout(&dir);
        let mut config = config_with(base.join("state"), dir.clone(), true);
        config.log_dir = dir.join("logs");
        let message = check_layout(&config).expect_err("must refuse");
        assert!(message.contains("log_dir is inside it"), "{}", message);
    }

    #[test]
    fn clean_allows_state_next_to_the_job_directory() {
        let base = crate::testutil::scratch("layout-clean-outside");
        let dir = base.join("site");
        git_checkout(&dir);
        let config = config_with(base.join("state"), dir, true);
        check_layout(&config).expect("sibling state dir is fine");
    }

    #[test]
    fn a_symlink_cannot_hide_a_state_dir_inside_the_job_directory() {
        let base = crate::testutil::scratch("layout-clean-link");
        let dir = base.join("site");
        git_checkout(&dir);
        let link = base.join("link-to-site");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir, &link).expect("symlink");
        #[cfg(not(unix))]
        {
            // Without symlinks there is nothing to hide behind.
            return;
        }
        // The literal paths do not overlap; only the resolved ones do.
        let config = config_with(link.join("state"), dir, true);
        let message = check_layout(&config).expect_err("must see through the link");
        assert!(message.contains("is inside it"), "{}", message);
    }

    // Without clean, nothing is deleted, so a state dir inside the job
    // directory is unusual but harmless.
    #[test]
    fn checkout_without_clean_permits_an_inside_state_dir() {
        let base = crate::testutil::scratch("layout-noclean-inside");
        let dir = base.join("site");
        git_checkout(&dir);
        let config = config_with(dir.join(".hooksd"), dir, false);
        check_layout(&config).expect("no clean, no deletion");
    }

    #[test]
    fn two_jobs_may_not_share_a_directory() {
        let base = crate::testutil::scratch("layout-overlap");
        let dir = base.join("site");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut config = config::Config {
            state_dir: base.join("state"),
            log_dir: base.join("logs"),
            keep_run_logs: 30,
            keep_event_logs: 90,
            webhook_trusted_proxies: Vec::new(),
            jobs: vec![job_at("a", &dir), job_at("b", &dir)],
        };
        let message = check_layout(&config).expect_err("must refuse");
        assert!(message.contains("give each job its own directory"), "{}", message);
        config.jobs.pop();
        check_layout(&config).expect("one job is fine");
    }

    #[test]
    fn a_relative_directory_is_refused() {
        let base = crate::testutil::scratch("layout-relative");
        std::fs::create_dir_all(base.join("rel")).expect("dir");
        let config = config::Config {
            state_dir: base.join("state"),
            log_dir: base.join("logs"),
            keep_run_logs: 30,
            keep_event_logs: 90,
            webhook_trusted_proxies: Vec::new(),
            jobs: vec![job_at("a", Path::new("rel"))],
        };
        let message = check_layout(&config).expect_err("must refuse");
        assert!(message.contains("must be absolute"), "{}", message);
    }
}
