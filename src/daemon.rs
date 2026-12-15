// The scheduling core: one cycle per job, which probe, compare, run, and record.
//
// A cycle is a plain function of a job plus its stored state, so it can be tested
// without a daemon, threads, or timers.

use crate::config::{Config, Job, Sync};
use crate::events::EventLog;
use crate::exec::{Outcome, Runner};
use crate::probe::{self, Probe};
use crate::state::{now, JobState, Store};
use crate::value::Value;
use crate::wake::Stop;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    // The tip is what we last processed.
    Unchanged,
    // A run happened.
    Ran(Outcome),
    // The tip moved but commands were not started.
    Skipped,
    // Enough failures for this tip. No more attempts.
    GaveUp,
    // The branch is not on the remote.
    Gone,
    // The remote could not be read.
    ProbeError(String),
    // The tip moved and the branch was readable, but the run could not start.
    RunFailed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cycle {
    pub action: Action,
    pub sha: Option<String>,
}

impl Cycle {
    fn new(action: Action, sha: Option<String>) -> Cycle {
        Cycle { action, sha }
    }
}

pub struct Engine {
    store: Store,
    runner: Runner,
    events: EventLog,
    log_dir: PathBuf,
    verbose: bool,
    stop: Arc<Stop>,
}

impl Engine {
    pub fn new(config: &Config, stop: Arc<Stop>, verbose: bool) -> std::io::Result<Engine> {
        let store = Store::new(&config.state_dir);
        store.ensure()?;
        let events = EventLog::new(&config.log_dir.join("events"));
        events.ensure()?;
        let runner = Runner::new(&config.state_dir, stop.clone())?;
        Ok(Engine { store, runner, events, log_dir: config.log_dir.clone(), verbose, stop })
    }

    #[cfg(test)]
    pub fn new_bare(config: &Config) -> Engine {
        let store = Store::new(&config.state_dir);
        let _ = store.ensure();
        let stop = Stop::new();
        Engine {
            store,
            runner: Runner::new(&config.state_dir, stop.clone()).expect("runner"),
            events: EventLog::new(&config.log_dir.join("events")),
            log_dir: config.log_dir.clone(),
            verbose: true,
            stop,
        }
    }

    // The one shutdown event, shared by every loop, the listener and the runs.
    pub fn stop_flag(&self) -> Arc<Stop> {
        self.stop.clone()
    }

    // Anything a dead daemon left running gets killed before we start.
    pub fn reap(&self) {
        self.runner.reap_stale();
    }

    // Drops log files past their retention. Runs at startup and whenever the date
    // changes, so a daemon that runs for weeks still cleans up.
    pub fn prune_logs(
        &self,
        jobs: &[crate::rotation::JobRetention],
        keep_event_days: u32,
    ) -> crate::rotation::Summary {
        let rotation = crate::rotation::Rotation::new(&self.log_dir);
        let summary = rotation.prune_all(jobs, &self.events, keep_event_days, now());
        if !summary.is_empty() {
            eprintln!(
                "hooksd: removed {} old run-log day(s), {} old event file(s), and trimmed {} event file(s) for jobs with shorter retention",
                summary.run_days_removed,
                summary.event_files_removed,
                summary.event_files_partially_pruned
            );
        }
        summary
    }

    pub fn cycle(&self, job: &Job) -> Cycle {
        let mut state = self.store.load(&job.id);

        let sha = match probe::branch(&job.url, &job.refname()) {
            Probe::Sha(sha) => sha,
            Probe::Gone => {
                self.record(job, &state, Event::new(Kind::BranchGone).detail(&job.refname()));
                return Cycle::new(Action::Gone, None);
            }
            Probe::Err(message) => {
                self.record(job, &state, Event::new(Kind::ProbeError).detail(&message));
                return Cycle::new(Action::ProbeError(message), None);
            }
        };

        if state.acked.as_deref() == Some(sha.as_str()) {
            self.record(
                job,
                &state,
                Event::new(Kind::Unchanged)
                    .sha(&sha)
                    .detail("remote branch is still at the recorded commit"),
            );
            return Cycle::new(Action::Unchanged, Some(sha));
        }

        // What was fully processed before this attempt. Every event about this
        // change reports it, so a log reader can see old -> new in one line.
        let previous = state.acked.clone();

        state.note_tip(&sha);
        if state.exhausted(job.max_attempts) {
            // Already reported when the limit was reached. Say nothing more until
            // the branch moves, which resets the count above.
            let _ = self.store.save(&job.id, &state);
            return Cycle::new(Action::GaveUp, Some(sha));
        }

        // Fast-forward the working directory before running, when asked to.
        if let Sync::Checkout { clean } = job.sync {
            match crate::checkout::update(job, &sha, clean) {
                Ok(moved) => {
                    self.record(
                        job,
                        &state,
                        Event::new(Kind::Checkout).sha(&sha).previous(previous.as_deref()),
                    );
                    // A directory already at the target commit with no failed
                    // attempts behind it has nothing new to deploy. This is how
                    // an interrupted self-restart looks after the daemon comes
                    // back: the checkout landed, but the success was never recorded.
                    if !moved && state.attempts == 0 {
                        self.record(
                            job,
                            &state,
                            Event::new(Kind::Unchanged)
                                .sha(&sha)
                                .previous(previous.as_deref())
                                .detail("working directory is already at this commit; commands were not run"),
                        );
                        return Cycle::new(Action::Skipped, Some(sha));
                    }
                }
                Err(message) => {
                    state.attempts += 1;
                    let given_up = state.attempts >= job.max_attempts;
                    let _ = self.store.save(&job.id, &state);
                    self.record(
                        job,
                        &state,
                        Event::new(Kind::CheckoutFailed).sha(&sha).detail(&message),
                    );
                    if given_up {
                        self.record(
                            job,
                            &state,
                            Event::new(Kind::GaveUp).sha(&sha).detail(&message),
                        );
                        return Cycle::new(Action::GaveUp, Some(sha));
                    }
                    return Cycle::new(Action::Skipped, Some(sha));
                }
            }
        }

        // Read the directory's HEAD before the run, because a command can move the
        // checkout itself, and the point of recording it is to say what the run
        // started from. Only a success claims work is done, and a job with
        // sync: "run" can sit far behind the remote, so sha alone overstates what
        // was deployed.
        let head = crate::checkout::head(job);
        let report = match self.runner.run(job, &sha, &self.log_dir) {
            Ok(report) => report,
            Err(e) => {
                let message = format!("cannot start the run: {}", e);
                self.record(job, &state, Event::new(Kind::RunFailed).sha(&sha).detail(&message));
                // Not a ProbeError: the probe succeeded and the branch was fine.
                return Cycle::new(Action::RunFailed(message), Some(sha));
            }
        };

        let log_path = report.log.display().to_string();
        match &report.outcome {
            Outcome::Success { duration } => {
                state.acked = Some(sha.clone());
                state.attempts = 0;
                state.failed_sha = Some(sha.clone());
                let _ = self.store.save(&job.id, &state);
                self.record(
                    job,
                    &state,
                    Event::new(Kind::Success)
                        .sha(&sha)
                        .previous(previous.as_deref())
                        .head(head.as_deref())
                        .log(&log_path)
                        .timing(*duration),
                );
                Cycle::new(Action::Ran(Outcome::Success { duration: *duration }), Some(sha))
            }
            Outcome::Interrupted => {
                // Shutdown in the middle of a run. Do not count it against the job.
                Cycle::new(Action::Skipped, Some(sha))
            }
            other => {
                state.attempts += 1;
                let given_up = state.attempts >= job.max_attempts;
                let _ = self.store.save(&job.id, &state);
                let kind = if matches!(other, Outcome::TimedOut { .. }) {
                    Kind::Timeout
                } else {
                    Kind::Failure
                };
                let code = match other {
                    Outcome::Failed { code, .. } => *code,
                    _ => None,
                };
                let duration = match other {
                    Outcome::Failed { duration, .. } | Outcome::TimedOut { duration } => {
                        Some(*duration)
                    }
                    _ => None,
                };
                let mut record = Event::new(kind)
                    .sha(&sha)
                    .previous(previous.as_deref())
                    .log(&log_path)
                    .code(code);
                if let Some(duration) = duration {
                    record = record.timing(duration);
                }
                self.record(job, &state, record);
                if given_up {
                    let detail = format!(
                        "{} attempts failed for {}, not retrying until it moves",
                        state.attempts,
                        crate::probe::short(&sha)
                    );
                    self.record(job, &state, Event::new(Kind::GaveUp).sha(&sha).detail(&detail));
                    Cycle::new(Action::GaveUp, Some(sha))
                } else {
                    Cycle::new(Action::Ran(other.clone()), Some(sha))
                }
            }
        }
    }

    // Records are built field by field, so each call site states only what it knows.
    //
    // The file record and the console line carry different fields on purpose. The
    // file is machine-read and keeps the commit ids, because a reader rebuilding
    // history from it has nothing else to join on. The console is read by an
    // operator asking "what ran, and where", so it names the job directory and
    // drops the commit ids rather than spending a column on each.
    fn record(&self, job: &Job, state: &JobState, event: Event<'_>) {
        let mut fields = vec![
            ("ts".to_string(), Value::Num(now() as f64)),
            ("job".to_string(), Value::Str(job.id.clone())),
            ("event".to_string(), Value::Str(event.kind.as_str().to_string())),
            ("attempt".to_string(), Value::Num(state.attempts as f64)),
            ("max_attempts".to_string(), Value::Num(job.max_attempts as f64)),
            ("dir".to_string(), Value::Str(job.dir.display().to_string())),
        ];
        let mut push_str = |key: &str, value: Option<&str>| {
            if let Some(value) = value {
                fields.push((key.to_string(), Value::Str(value.to_string())));
            }
        };
        push_str("sha", event.sha);
        push_str("prev", event.previous);
        push_str("head", event.head);
        push_str("log", event.log);
        push_str("detail", event.detail);
        if let Some(seconds) = event.seconds {
            fields.push(("duration_s".to_string(), Value::Num(seconds)));
        }
        if let Some(code) = event.code {
            fields.push(("code".to_string(), Value::Num(code as f64)));
        }
        if self.verbose {
            eprintln!("{}", console_line(now(), job, state, &event));
        }
        if let Err(e) = self.events.append(&Value::Map(fields)) {
            eprintln!("hooksd: {}: cannot write the event log: {}", job.id, e);
        }
    }
}

// One console event as a line of CSV, in the order an operator asks the questions:
// when, which job, which directory, what happened, then the attempt count and
// whatever else this event carries.
//
// Quoted because every one of these values can contain a comma: a directory can,
// and a failure detail from git usually does.
fn console_line(at: u64, job: &Job, state: &JobState, event: &Event<'_>) -> String {
    let mut cells = vec![
        crate::events::time_stamp(at),
        job.id.clone(),
        job.dir.display().to_string(),
        event.kind.as_str().to_string(),
        state.attempts.to_string(),
        job.max_attempts.to_string(),
    ];
    let mut push = |value: Option<String>| {
        if let Some(value) = value {
            cells.push(value);
        }
    };
    push(event.seconds.map(|seconds| format!("{:.2}", seconds)));
    push(event.code.map(|code| code.to_string()));
    push(event.log.map(|log| log.to_string()));
    push(event.detail.map(|detail| detail.to_string()));
    cells
        .iter()
        .map(|cell| format!("\"{}\"", cell.replace('"', "\"\"")))
        .collect::<Vec<String>>()
        .join(",")
}

// What happened, named once so the log field set is easy to read.
//
// The name is a value, not a string: every event that can be written is in this
// list, so a misspelt name is a compile error instead of a record nobody can
// grep for, and the manual's list of events is generated from the same list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Success,
    Failure,
    Timeout,
    GaveUp,
    Unchanged,
    Checkout,
    CheckoutFailed,
    ProbeError,
    BranchGone,
    RunFailed,
}

// The words the event file and the console line carry. One constant per kind,
// so check/doc-drift.sh compares the manual's list against the same values the
// match returns instead of against a second copy.
pub const NAME_SUCCESS: &str = "success";
pub const NAME_FAILURE: &str = "failure";
pub const NAME_TIMEOUT: &str = "timeout";
pub const NAME_GAVE_UP: &str = "gave_up";
pub const NAME_UNCHANGED: &str = "unchanged";
pub const NAME_CHECKOUT: &str = "checkout";
pub const NAME_CHECKOUT_FAILED: &str = "checkout_failed";
pub const NAME_PROBE_ERROR: &str = "probe_error";
pub const NAME_BRANCH_GONE: &str = "branch_gone";
pub const NAME_RUN_FAILED: &str = "run_failed";

impl Kind {
    // The word that appears in the event file and on the console line. Changing
    // one of these breaks a reader's grep, so it is a deliberate edit here.
    //
    // The match is exhaustive on purpose: a new kind that has no word is a
    // compile error, so the set of names cannot fall behind the set of kinds.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Success => NAME_SUCCESS,
            Kind::Failure => NAME_FAILURE,
            Kind::Timeout => NAME_TIMEOUT,
            Kind::GaveUp => NAME_GAVE_UP,
            Kind::Unchanged => NAME_UNCHANGED,
            Kind::Checkout => NAME_CHECKOUT,
            Kind::CheckoutFailed => NAME_CHECKOUT_FAILED,
            Kind::ProbeError => NAME_PROBE_ERROR,
            Kind::BranchGone => NAME_BRANCH_GONE,
            Kind::RunFailed => NAME_RUN_FAILED,
        }
    }
}

#[cfg(test)]
impl Kind {
    // Every name in the enum, for the test that keeps check/doc-drift.sh's list
    // and this one equal. Derived from as_str rather than written out again, so
    // the test cannot agree with a copy instead of with the code.
    pub const ALL: [Kind; 10] = [
        Kind::Success,
        Kind::Failure,
        Kind::Timeout,
        Kind::GaveUp,
        Kind::Unchanged,
        Kind::Checkout,
        Kind::CheckoutFailed,
        Kind::ProbeError,
        Kind::BranchGone,
        Kind::RunFailed,
    ];
}

#[derive(Debug, Clone)]
pub struct Event<'a> {
    pub kind: Kind,
    pub sha: Option<&'a str>,
    /// The commit that was fully processed before this event.
    pub previous: Option<&'a str>,
    /// The commit the job directory actually had checked out. Present on a
    /// success and omitted when the directory had no HEAD.
    pub head: Option<&'a str>,
    pub log: Option<&'a str>,
    pub detail: Option<&'a str>,
    // Seconds, rounded to two decimals. Seconds rather than milliseconds because
    // every number in this log is read by a person estimating how long a deploy takes.
    pub seconds: Option<f64>,
    pub code: Option<i32>,
}

impl<'a> Event<'a> {
    pub fn new(kind: Kind) -> Event<'a> {
        Event {
            kind,
            sha: None,
            previous: None,
            head: None,
            log: None,
            detail: None,
            seconds: None,
            code: None,
        }
    }

    pub fn previous(mut self, previous: Option<&'a str>) -> Event<'a> {
        self.previous = previous;
        self
    }

    pub fn head(mut self, head: Option<&'a str>) -> Event<'a> {
        self.head = head;
        self
    }

    pub fn sha(mut self, sha: &'a str) -> Event<'a> {
        self.sha = Some(sha);
        self
    }

    pub fn log(mut self, log: &'a str) -> Event<'a> {
        self.log = Some(log);
        self
    }

    pub fn detail(mut self, detail: &'a str) -> Event<'a> {
        self.detail = Some(detail);
        self
    }

    // Rounded here rather than at each writer, so the console line and the event
    // file cannot report two different durations for the same run.
    pub fn timing(mut self, duration: std::time::Duration) -> Event<'a> {
        self.seconds = Some((duration.as_secs_f64() * 100.0).round() / 100.0);
        self
    }

    pub fn code(mut self, code: Option<i32>) -> Event<'a> {
        self.code = code;
        self
    }
}

// A job's loop. It has no timer and never probes on its own: it waits for the
// webhook listener to send a trigger, and stops promptly on shutdown.
//
// The channel has no timeout. A closed channel means the listener that sends on
// it is gone, which is a shutdown in progress, so the loop waits for the stop
// rather than spinning on a dead sender.
pub fn job_loop(job: Job, engine: Arc<Engine>, wake: mpsc::Receiver<()>) {
    let stop = engine.stop_flag();
    loop {
        if stop.stopped() {
            return;
        }
        match wake.recv() {
            Ok(()) => {}
            Err(_) => {
                stop.wait();
                return;
            }
        }
        if stop.stopped() {
            return;
        }
        engine.cycle(&job);
    }
}

// Shared table of wake channels for jobs, so the webhook thread can trigger one.
pub type WakeTable = Arc<Mutex<Vec<(String, mpsc::Sender<()>)>>>;

pub fn wake(table: &WakeTable, id: &str) -> bool {
    let senders = table.lock().expect("wake table");
    for (job_id, sender) in senders.iter() {
        if job_id == id {
            return sender.send(()).is_ok();
        }
    }
    false
}

// Tell every job to look again. Shutdown needs this: a job blocked on its
// channel is waiting for a message, not for the stop flag, so the flag alone
// never reaches it and joining the loop would block forever.
pub fn wake_all(table: &WakeTable) {
    let senders = table.lock().expect("wake table");
    for (_, sender) in senders.iter() {
        let _ = sender.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Sync;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    struct Fixture {
        base: PathBuf,
        remote: PathBuf,
        work: PathBuf,
        marker: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let base = crate::testutil::scratch(&format!("cycle-{}", name));
            let remote = base.join("remote.git");
            let work = base.join("work");
            let marker = base.join("runs.txt");
            git(&base, &["init", "-q", "--bare", path(&remote)]);
            git(&base, &["init", "-q", "-b", "main", path(&work)]);
            let mut fixture = Fixture { base, remote, work, marker };
            fixture.commit("first");
            fixture.push();
            fixture
        }

        fn commit(&mut self, message: &str) {
            fs::write(self.work.join("a.txt"), format!("{}\n", message)).expect("write");
            git(&self.work, &["add", "."]);
            git(&self.work, &["commit", "-qm", message]);
        }

        fn push(&self) {
            git(&self.work, &["push", "-q", path(&self.remote), "main"]);
        }

        fn job(&self, commands: &[&str], max_attempts: u32) -> Job {
            Job {
                id: "t".to_string(),
                url: path(&self.remote).to_string(),
                branch: "main".to_string(),
                dir: self.base.clone(),
                sync: Sync::Run,
                commands: commands.iter().map(|c| c.to_string()).collect(),
                timeout: Duration::from_secs(30),
                max_attempts,
                keep_run_logs: None,
                keep_event_logs: None,
            }
        }

        fn config(&self) -> Config {
            Config {
                state_dir: self.base.join("state"),
                log_dir: self.base.join("logs"),
                keep_run_logs: 30,
                keep_event_logs: 90,
                webhook_trusted_proxies: Vec::new(),
                jobs: Vec::new(),
            }
        }

        fn engine(&self) -> Engine {
            let mut config = self.config();
            std::fs::create_dir_all(&config.state_dir).expect("state dir");
            // Point the run at the fixture so commands can count their calls.
            let marker = self.marker.display().to_string();
            config.jobs.push(self.job(&[&format!("echo run >> {}", marker)], 3));
            Engine::new_bare(&config)
        }

        fn run_count(&self) -> usize {
            fs::read_to_string(&self.marker).map(|t| t.lines().count()).unwrap_or(0)
        }

        fn events(&self) -> Vec<Value> {
            let dir = self.base.join("logs").join("events");
            let mut out = Vec::new();
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    for line in fs::read_to_string(&path).expect("read").lines() {
                        if let Ok(value) = crate::json::parse(line) {
                            out.push(value);
                        }
                    }
                }
            }
            out
        }

        fn event_names(&self) -> Vec<String> {
            self.events()
                .iter()
                .filter_map(|e| e.get("event").and_then(|v| v.as_str()).map(|s| s.to_string()))
                .collect()
        }
    }

    fn path(p: &Path) -> &str {
        p.to_str().expect("utf8")
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {:?} failed", args);
    }

    #[test]
    fn the_first_cycle_runs_and_records_the_commit() {
        let fixture = Fixture::new("first");
        let engine = fixture.engine();
        let job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        let cycle = engine.cycle(&job);
        assert!(matches!(cycle.action, Action::Ran(Outcome::Success { .. })), "{:?}", cycle.action);
        assert_eq!(fixture.run_count(), 1);
        assert!(fixture.event_names().contains(&"success".to_string()));
        let state = Store::new(&fixture.base.join("state")).load("t");
        assert!(state.acked.is_some(), "the commit should be recorded as done");
        // The directory is not a repository, so there is no HEAD to record. The
        // field is left out rather than filled with a placeholder.
        let success = fixture
            .events()
            .into_iter()
            .find(|e| e.get("event").and_then(|v| v.as_str()) == Some("success"))
            .expect("a success event");
        assert!(success.get("head").is_none(), "no HEAD means no head field");
    }

    #[test]
    fn a_second_cycle_does_nothing() {
        let fixture = Fixture::new("second");
        let engine = fixture.engine();
        let job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        engine.cycle(&job);
        let cycle = engine.cycle(&job);
        assert_eq!(cycle.action, Action::Unchanged);
        assert_eq!(fixture.run_count(), 1, "commands must not run twice");
    }

    #[test]
    fn a_webhook_for_an_unchanged_branch_logs_and_runs_nothing() {
        let fixture = Fixture::new("webhook-unchanged");
        let engine = fixture.engine();
        let job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        assert!(matches!(engine.cycle(&job).action, Action::Ran(Outcome::Success { .. })));
        let cycle = engine.cycle(&job);
        assert_eq!(cycle.action, Action::Unchanged);
        assert_eq!(fixture.run_count(), 1, "commands must not run twice");
        let unchanged = fixture.event_names().iter().filter(|e| *e == "unchanged").count();
        assert_eq!(unchanged, 1, "the skipped webhook is logged: {:?}", fixture.event_names());
    }

    #[test]
    fn a_directory_already_at_the_tip_skips_the_commands_and_logs() {
        let fixture = Fixture::new("already-tip");
        let engine = fixture.engine();
        let deploy = fixture.base.join("deploy");
        fs::create_dir_all(&deploy).expect("deploy dir");
        let mut job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        job.dir = deploy;
        job.sync = Sync::Checkout { clean: false };
        let sha = match probe::branch(&job.url, &job.refname()) {
            Probe::Sha(sha) => sha,
            other => panic!("expected a sha, got {:?}", other),
        };
        assert!(
            crate::checkout::update(&job, &sha, false).expect("checkout"),
            "the directory moves to the tip first"
        );

        let cycle = engine.cycle(&job);
        assert_eq!(cycle.action, Action::Skipped);
        assert_eq!(fixture.run_count(), 0, "a directory already at the tip must not run commands");
        assert!(fixture.event_names().contains(&"unchanged".to_string()));
        let state = Store::new(&fixture.base.join("state")).load("t");
        assert_eq!(state.acked, None, "skipping must not record work as done");
    }

    #[test]
    fn a_failed_run_is_retried_even_though_the_directory_already_moved() {
        let fixture = Fixture::new("checkout-retry");
        let engine = fixture.engine();
        let deploy = fixture.base.join("deploy");
        fs::create_dir_all(&deploy).expect("deploy dir");
        let mut job = fixture.job(&[&format!("echo run >> {}; exit 9", path(&fixture.marker))], 3);
        job.dir = deploy;
        job.sync = Sync::Checkout { clean: false };
        let first = engine.cycle(&job);
        assert!(
            matches!(first.action, Action::Ran(Outcome::Failed { code: Some(9), .. })),
            "{:?}",
            first.action
        );
        let second = engine.cycle(&job);
        assert!(
            matches!(second.action, Action::Ran(Outcome::Failed { code: Some(9), .. })),
            "{:?}",
            second.action
        );
        assert_eq!(fixture.run_count(), 2);
        assert_eq!(Store::new(&fixture.base.join("state")).load("t").attempts, 2);
    }

    #[test]
    fn a_new_commit_runs_again() {
        let mut fixture = Fixture::new("moves");
        let engine = fixture.engine();
        let job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        engine.cycle(&job);
        fixture.commit("second");
        fixture.push();
        let cycle = engine.cycle(&job);
        assert!(matches!(cycle.action, Action::Ran(Outcome::Success { .. })), "{:?}", cycle.action);
        assert_eq!(fixture.run_count(), 2);
    }

    #[test]
    fn stdout_errors_are_named_after_the_job() {
        let fixture = Fixture::new("logname");
        let engine = fixture.engine();
        let job = fixture.job(&["echo hello"], 3);
        engine.cycle(&job);
        // <log_dir>/<job>/<date>/<time>-<sha>.log
        let job_dir = fixture.base.join("logs").join("t");
        let days: Vec<_> = fs::read_dir(&job_dir).expect("job log dir").flatten().collect();
        assert_eq!(days.len(), 1, "one date directory");
        let files: Vec<_> = fs::read_dir(days[0].path()).expect("day dir").flatten().collect();
        assert_eq!(files.len(), 1, "one run log");
        let name = files[0].file_name().to_string_lossy().to_string();
        assert!(name.ends_with(".log"), "{:?}", name);
        let text = fs::read_to_string(files[0].path()).expect("read");
        assert!(text.contains("hello"));
    }

    #[test]
    fn a_failure_is_retried_and_counted() {
        let fixture = Fixture::new("retry");
        let engine = fixture.engine();
        let job = fixture.job(&["exit 9"], 3);
        let first = engine.cycle(&job);
        assert!(
            matches!(first.action, Action::Ran(Outcome::Failed { code: Some(9), .. })),
            "{:?}",
            first.action
        );

        let state = Store::new(&fixture.base.join("state")).load("t");
        assert_eq!(state.attempts, 1);
        assert_eq!(state.acked, None, "a failure must not be marked done");
        assert!(fixture.event_names().contains(&"failure".to_string()));
    }

    #[test]
    fn retries_stop_at_max_attempts_and_the_stop_is_logged() {
        let fixture = Fixture::new("giveup");
        let engine = fixture.engine();
        let job = fixture.job(&["exit 9"], 3);
        for _ in 0..3 {
            engine.cycle(&job);
        }
        let state = Store::new(&fixture.base.join("state")).load("t");
        assert_eq!(state.attempts, 3, "three attempts, not four");
        let events = fixture.event_names();
        assert_eq!(events.iter().filter(|e| *e == "failure").count(), 3);
        assert_eq!(events.iter().filter(|e| *e == "gave_up").count(), 1, "{:?}", events);

        // Further cycles must not run the commands again.
        let cycle = engine.cycle(&job);
        assert_eq!(cycle.action, Action::GaveUp);
        assert_eq!(
            fixture.event_names().iter().filter(|e| *e == "gave_up").count(),
            1,
            "only once"
        );
    }

    #[test]
    fn a_new_commit_after_giving_up_tries_again() {
        let mut fixture = Fixture::new("recover");
        let engine = fixture.engine();
        let job = fixture.job(&["exit 9"], 2);
        engine.cycle(&job);
        engine.cycle(&job);
        assert_eq!(Store::new(&fixture.base.join("state")).load("t").attempts, 2);

        fixture.commit("fixed");
        fixture.push();
        let cycle = engine.cycle(&job);
        // The new tip resets the count, so a run happens and fails again (once).
        assert!(matches!(cycle.action, Action::Ran(_)), "{:?}", cycle.action);
        let state = Store::new(&fixture.base.join("state")).load("t");
        assert_eq!(state.attempts, 1, "the count restarts for the new tip");
    }

    #[test]
    fn a_missing_repository_is_a_probe_error_and_is_logged() {
        let fixture = Fixture::new("probeerr");
        let engine = fixture.engine();
        let mut job = fixture.job(&["true"], 3);
        job.url = fixture.base.join("nowhere.git").display().to_string();
        let cycle = engine.cycle(&job);
        assert!(matches!(cycle.action, Action::ProbeError(_)), "{:?}", cycle.action);
        assert!(fixture.event_names().contains(&"probe_error".to_string()));
        let state = Store::new(&fixture.base.join("state")).load("t");
        assert_eq!(state.attempts, 0, "a network failure is not the job's fault");
        assert_eq!(state.acked, None);
    }

    // A run that cannot even start used to be reported as a probe error, which
    // says the remote was unreadable. It was readable: the tip moved, and then
    // the runner failed. The two need different names because they send a
    // reader looking in different places.
    #[test]
    fn a_run_that_cannot_start_is_not_reported_as_a_probe_error() {
        let fixture = Fixture::new("runstart");
        let engine = fixture.engine();
        let job = fixture.job(&["true"], 3);
        // Removing state_dir from under the engine makes writing the run script
        // fail, which is how a run fails to start in practice.
        std::fs::remove_dir_all(fixture.base.join("state")).expect("state dir");
        std::fs::write(fixture.base.join("state"), "not a directory").expect("plant a file");
        let cycle = engine.cycle(&job);
        match &cycle.action {
            Action::RunFailed(message) => assert!(message.contains("cannot start"), "{}", message),
            other => panic!("expected a run failure, got {:?}", other),
        }
        assert_ne!(cycle.sha, None, "the remote was read, so the sha is known");
    }

    #[test]
    fn a_deleted_branch_is_reported_and_keeps_the_acknowledged_commit() {
        let fixture = Fixture::new("gone");
        let engine = fixture.engine();
        let job = fixture.job(&["true"], 3);
        engine.cycle(&job);
        let acked = Store::new(&fixture.base.join("state")).load("t").acked;
        assert!(acked.is_some());

        git(&fixture.work, &["push", "-q", path(&fixture.remote), "--delete", "main"]);
        let cycle = engine.cycle(&job);
        assert_eq!(cycle.action, Action::Gone);
        assert!(fixture.event_names().contains(&"branch_gone".to_string()));
        assert_eq!(
            Store::new(&fixture.base.join("state")).load("t").acked,
            acked,
            "losing the branch must not erase history"
        );
    }

    // The console line is read by an operator who wants to know where a job runs.
    // The commit ids are the one thing they never read from it, so it must not
    // carry them; the event file still does, which is asserted below.
    #[test]
    fn the_console_line_names_the_directory_and_not_the_commit() {
        let fixture = Fixture::new("console");
        let engine = fixture.engine();
        let job = fixture.job(&["true"], 3);
        engine.cycle(&job);
        let event = Event::new(Kind::Success)
            .sha("ed591aae28154b572c66fb15af6e2ae9a81e0bf7")
            .previous(Some("c442f749dee7125150778b20cc0225a75a3bd328"))
            .log("/var/log/hooksd/t/2023-11-14/221320-ed591aae.log")
            .timing(Duration::from_millis(56_841));
        let line = console_line(1_700_000_000, &job, &JobState::default(), &event);
        let cells: Vec<&str> = line.split(',').collect();
        // Local, so the expected value is whatever this host's zone says; the shape
        // is what the assertion is about, plus that it is not a bare number.
        let expected_time = format!("\"{}\"", crate::events::time_stamp(1_700_000_000));
        assert_eq!(cells[0], expected_time, "a readable time, not a number");
        assert!(cells[0].contains('-') && cells[0].contains(':'), "{}", cells[0]);
        assert_eq!(cells[1], "\"t\"");
        assert_eq!(cells[2], format!("\"{}\"", fixture.base.display()));
        assert_eq!(cells[3], "\"success\"");
        assert!(line.contains("\"56.84\""), "seconds to two decimals: {}", line);
        assert_eq!(
            event.seconds,
            Some(56.84),
            "the recorded duration is the one the console printed"
        );
        // The run log name embeds the commit, which is a path and not a field. What
        // must not appear is a cell holding the commit itself.
        for sha in
            ["ed591aae28154b572c66fb15af6e2ae9a81e0bf7", "c442f749dee7125150778b20cc0225a75a3bd328"]
        {
            assert!(!cells.contains(&format!("\"{}\"", sha).as_str()), "no commit cell: {}", line);
        }
    }

    // A comma in a directory or in git's complaint would otherwise shift every
    // later column by one, which is how a CSV log becomes unreadable.
    #[test]
    fn a_comma_in_a_value_stays_inside_its_cell() {
        let fixture = Fixture::new("csv");
        let job = fixture.job(&["true"], 3);
        let event = Event::new(Kind::Failure).detail("remote said \"no, not today\"");
        let line = console_line(1_700_000_000, &job, &JobState::default(), &event);
        assert!(line.contains("\"remote said \"\"no, not today\"\"\""), "{}", line);
    }

    #[test]
    fn a_success_event_names_the_commit_it_replaced() {
        // The failure this guards: prev was read after the state update, so every
        // event claimed the new commit replaced itself.
        let mut fixture = Fixture::new("prev");
        let engine = fixture.engine();
        let job = fixture.job(&["true"], 3);
        engine.cycle(&job);
        let first = Store::new(&fixture.base.join("state")).load("t").acked.expect("first acked");

        fixture.commit("second");
        fixture.push();
        engine.cycle(&job);

        let successes: Vec<Value> = fixture
            .events()
            .into_iter()
            .filter(|e| e.get("event").and_then(|v| v.as_str()) == Some("success"))
            .collect();
        assert_eq!(successes.len(), 2, "two commits, two successes");
        let second = &successes[1];
        let prev = second.get("prev").and_then(|v| v.as_str()).expect("prev");
        let sha = second.get("sha").and_then(|v| v.as_str()).expect("sha");
        assert_eq!(
            second.get("dir").and_then(|v| v.as_str()),
            Some(fixture.base.display().to_string().as_str()),
            "the event file records where the job runs"
        );
        assert_eq!(prev, first, "prev must be the commit that was replaced");
        assert_ne!(prev, sha, "prev must not be the new commit");
    }

    // The failure this guards: a job with sync: "run" that sits behind the
    // remote is recorded as done at the remote tip, which overstates what was
    // deployed. The success carries the directory's own HEAD as the evidence.
    #[test]
    fn a_success_event_records_the_directory_head_when_it_lags_the_remote() {
        let mut fixture = Fixture::new("behind");
        let engine = fixture.engine();
        let deploy = fixture.base.join("deploy");
        let deployed = match probe::branch(path(&fixture.remote), "refs/heads/main") {
            Probe::Sha(sha) => sha,
            other => panic!("expected a sha, got {:?}", other),
        };
        git(&fixture.base, &["clone", "-q", "-b", "main", path(&fixture.remote), path(&deploy)]);
        fixture.commit("second");
        fixture.push();

        let mut job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        job.dir = deploy;
        job.sync = Sync::Run;
        let cycle = engine.cycle(&job);
        assert!(matches!(cycle.action, Action::Ran(Outcome::Success { .. })), "{:?}", cycle.action);

        let success = fixture
            .events()
            .into_iter()
            .find(|e| e.get("event").and_then(|v| v.as_str()) == Some("success"))
            .expect("a success event");
        let sha = success.get("sha").and_then(|v| v.as_str()).expect("sha").to_string();
        let head = success.get("head").and_then(|v| v.as_str()).expect("head").to_string();
        assert_eq!(head, deployed, "head is the commit the directory had checked out");
        assert_ne!(head, sha, "sha is the remote tip the directory never reached");
    }

    #[test]
    fn a_checkout_job_success_records_head_equal_to_sha() {
        let fixture = Fixture::new("head-sha");
        let engine = fixture.engine();
        let deploy = fixture.base.join("deploy");
        fs::create_dir_all(&deploy).expect("deploy dir");
        let mut job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        job.dir = deploy;
        job.sync = Sync::Checkout { clean: false };
        let cycle = engine.cycle(&job);
        assert!(matches!(cycle.action, Action::Ran(Outcome::Success { .. })), "{:?}", cycle.action);

        let events = fixture.events();
        let success = events
            .iter()
            .find(|e| e.get("event").and_then(|v| v.as_str()) == Some("success"))
            .expect("a success event");
        let sha = success.get("sha").and_then(|v| v.as_str()).expect("sha");
        let head = success.get("head").and_then(|v| v.as_str()).expect("head");
        assert_eq!(head, sha, "the directory was checked out at the commit it deployed");

        let checkout = events
            .iter()
            .find(|e| e.get("event").and_then(|v| v.as_str()) == Some("checkout"))
            .expect("a checkout event");
        assert!(checkout.get("head").is_none(), "only a success claims what the directory held");
    }

    #[test]
    fn a_timeout_is_logged_as_a_timeout() {
        let fixture = Fixture::new("timeout");
        let engine = fixture.engine();
        let mut job = fixture.job(&["sleep 900"], 3);
        job.timeout = Duration::from_secs(1);
        let cycle = engine.cycle(&job);
        assert!(
            matches!(cycle.action, Action::Ran(Outcome::TimedOut { .. })),
            "{:?}",
            cycle.action
        );
        assert!(fixture.event_names().contains(&"timeout".to_string()));
    }

    // A name shared by two kinds makes one of them impossible to grep for, and
    // a name that is not lower snake case breaks every reader that parses it.
    // check/doc-drift.sh asserts the same list against the manual.
    // A run that cannot start is not a probe error: the remote was readable and
    // the tip moved, so the name has to say where the failure actually was.
    #[test]
    fn a_run_that_cannot_start_has_its_own_event_name() {
        let fixture = Fixture::new("runfailed-name");
        let engine = fixture.engine();
        let job = fixture.job(&["true"], 3);
        std::fs::remove_dir_all(fixture.base.join("state")).expect("state dir");
        std::fs::write(fixture.base.join("state"), "not a directory").expect("plant a file");
        engine.cycle(&job);
        assert!(fixture.event_names().contains(&NAME_RUN_FAILED.to_string()));
        assert!(!fixture.event_names().contains(&NAME_PROBE_ERROR.to_string()));
    }

    #[test]
    fn every_event_kind_has_its_own_name() {
        let mut names: Vec<&str> = Kind::ALL.iter().map(|kind| kind.as_str()).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(count, names.len(), "two kinds share a name: {:?}", names);
        for name in &names {
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "event names are lower snake case: {}",
                name
            );
        }
    }

    #[test]
    fn the_wake_table_targets_the_right_job() {
        let table: WakeTable = Arc::new(Mutex::new(Vec::new()));
        let (tx_a, rx_a) = mpsc::channel();
        let (tx_b, rx_b) = mpsc::channel();
        table.lock().expect("lock").push(("a".to_string(), tx_a));
        table.lock().expect("lock").push(("b".to_string(), tx_b));
        assert!(wake(&table, "b"));
        assert!(rx_b.try_recv().is_ok());
        assert!(rx_a.try_recv().is_err());
        assert!(!wake(&table, "missing"));
    }

    #[test]
    fn a_stopped_loop_exits_without_another_cycle() {
        let fixture = Fixture::new("stoploop");
        let engine = Arc::new(fixture.engine());
        let stop = engine.stop_flag();
        let table: WakeTable = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        table.lock().expect("lock").push(("t".to_string(), tx));
        let job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        let handle = thread::spawn(move || job_loop(job, engine, rx));
        assert!(wake(&table, "t"), "one trigger");
        for _ in 0..100 {
            if fixture.run_count() == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fixture.run_count(), 1);
        let stopped_at = Instant::now();
        stop.stop();
        // The loop is blocked on its channel, which only wake_all reaches, the
        // same way the daemon's shutdown path does it.
        wake_all(&table);
        handle.join().expect("join");
        assert_eq!(fixture.run_count(), 1, "no run after stopping");
        assert!(
            stopped_at.elapsed() < Duration::from_secs(1),
            "a waiting loop must exit at once, took {:?}",
            stopped_at.elapsed()
        );
    }

    #[test]
    fn a_webhook_loop_waits_for_a_trigger_before_cycling() {
        let fixture = Fixture::new("webhookloop");
        let engine = Arc::new(fixture.engine());
        let stop = engine.stop_flag();
        let (tx, rx) = mpsc::channel();
        let job = fixture.job(&[&format!("echo run >> {}", path(&fixture.marker))], 3);
        let handle = thread::spawn(move || job_loop(job, engine, rx));
        thread::sleep(Duration::from_millis(300));
        assert_eq!(fixture.run_count(), 0, "jobs do not probe on startup");
        tx.send(()).expect("trigger");
        for _ in 0..100 {
            if fixture.run_count() == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fixture.run_count(), 1, "a trigger runs one cycle");
        let stopped_at = Instant::now();
        stop.stop();
        handle.join().expect("join");
        assert_eq!(fixture.run_count(), 1, "no run after stopping");
        assert!(
            stopped_at.elapsed() < Duration::from_secs(1),
            "a waiting loop must exit at once, took {:?}",
            stopped_at.elapsed()
        );
    }

    // The failure this guards: a webhook loop blocked on its channel while the
    // stop sets only the flag. Nothing will ever send on that channel, so the
    // loop never looks at the flag and joining it at shutdown hangs forever.
    // Waking every job at shutdown is what ends it.
    #[test]
    fn waking_a_webhook_loop_that_is_blocked_on_its_channel() {
        let fixture = Fixture::new("wakeall");
        let engine = Arc::new(fixture.engine());
        let stop = engine.stop_flag();
        let table: WakeTable = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        table.lock().expect("lock").push(("t".to_string(), tx));
        let job = fixture.job(&["true"], 3);
        let handle = thread::spawn(move || job_loop(job, engine, rx));
        thread::sleep(Duration::from_millis(200));
        let stopped_at = Instant::now();
        stop.stop();
        // Nothing has reached the loop yet, which is the state that used to hang.
        thread::sleep(Duration::from_millis(100));
        assert!(!handle.is_finished(), "it is still blocked on the channel");
        wake_all(&table);
        handle.join().expect("join");
        assert!(
            stopped_at.elapsed() < Duration::from_secs(2),
            "a stopped webhook loop must exit, took {:?}",
            stopped_at.elapsed()
        );
        assert_eq!(fixture.run_count(), 0, "no cycle from the shutdown wake");
    }

    // A job never runs beside itself: two triggers while a run is in flight
    // queue one cycle each, and the second finds the tip unchanged. A second
    // copy of the same deploy would see the marker file the first one wrote.
    #[test]
    fn a_job_never_runs_beside_itself() {
        let fixture = Fixture::new("serial");
        let engine = Arc::new(fixture.engine());
        let table: WakeTable = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        table.lock().expect("lock").push(("t".to_string(), tx.clone()));
        let stop = engine.stop_flag();
        let guard = fixture.base.join("running");
        let command = format!(
            "if [ -f {g} ]; then echo overlap >> {m}; exit 99; fi; touch {g}; sleep 0.4; rm -f {g}; echo run >> {m}",
            g = path(&guard),
            m = path(&fixture.marker)
        );
        let job = fixture.job(&[&command], 3);
        let handle = thread::spawn(move || job_loop(job, engine, rx));
        tx.send(()).expect("first trigger");
        tx.send(()).expect("second trigger");
        for _ in 0..200 {
            if fixture.run_count() >= 1 && !guard.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let text = fs::read_to_string(&fixture.marker).expect("marker");
        assert_eq!(text.lines().count(), 1, "one run, no overlap: {:?}", text);
        assert!(!text.contains("overlap"), "the two cycles overlapped: {:?}", text);
        stop.stop();
        wake_all(&table);
        drop(tx);
        handle.join().expect("join");
    }

    // Different jobs never wait on each other: a slow job on one channel must
    // not delay a run on another job's channel.
    #[test]
    fn different_jobs_do_not_wait_on_each_other() {
        let fixture = Fixture::new("independent");
        let engine = Arc::new(fixture.engine());
        let slow_marker = fixture.base.join("slow.txt");
        let fast_marker = fixture.base.join("fast.txt");
        let (tx_slow, rx_slow) = mpsc::channel();
        let (tx_fast, rx_fast) = mpsc::channel();
        let slow_job = fixture.job(&[&format!("sleep 1; echo slow >> {}", path(&slow_marker))], 3);
        let fast_job = fixture.job(&[&format!("echo fast >> {}", path(&fast_marker))], 3);
        let slow = {
            let engine = engine.clone();
            thread::spawn(move || job_loop(slow_job, engine, rx_slow))
        };
        let fast = {
            let engine = engine.clone();
            thread::spawn(move || job_loop(fast_job, engine, rx_fast))
        };
        tx_slow.send(()).expect("slow trigger");
        thread::sleep(Duration::from_millis(100));
        let at = Instant::now();
        tx_fast.send(()).expect("fast trigger");
        for _ in 0..100 {
            if fast_marker.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(fast_marker.exists(), "the fast job ran while the slow one was busy");
        assert!(
            at.elapsed() < Duration::from_millis(800),
            "the fast job waited: {:?}",
            at.elapsed()
        );
        engine.stop_flag().stop();
        drop(tx_slow);
        drop(tx_fast);
        slow.join().expect("join slow");
        fast.join().expect("join fast");
    }

    // A job whose listener is gone must not spin on the closed channel:
    // it waits for the stop that closing implies. The failure mode is a thread
    // burning a core while the daemon shuts down.
    #[test]
    fn a_webhook_loop_with_no_listener_waits_for_the_stop() {
        let fixture = Fixture::new("deadchannel");
        let engine = Arc::new(fixture.engine());
        let stop = engine.stop_flag();
        let (tx, rx) = mpsc::channel::<()>();
        drop(tx);
        let job = fixture.job(&["true"], 3);
        let handle = thread::spawn(move || job_loop(job, engine, rx));
        thread::sleep(Duration::from_millis(200));
        assert!(!handle.is_finished(), "it must be waiting, not spinning");
        let stopped_at = Instant::now();
        stop.stop();
        handle.join().expect("join");
        assert!(stopped_at.elapsed() < Duration::from_secs(1), "took {:?}", stopped_at.elapsed());
        assert_eq!(fixture.run_count(), 0);
    }
}
