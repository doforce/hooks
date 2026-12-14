// Running a job's commands.
//
// Each run happens in its own process group so a timeout or a shutdown can take
// down everything the commands started, including background children. The group
// id is written to disk before waiting starts, so a daemon that was killed -9 can
// be cleaned up by the next start.

use crate::config::Job;
use crate::json;
use crate::state::{now, write_atomic};
use crate::value::Value;
use crate::wake::Stop;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// How long a group gets to exit after SIGTERM before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
// How often the group is re-checked while waiting for that grace to run out.
const POLL: Duration = Duration::from_millis(20);
// A child exit cannot be awaited without a waitpid thread, so the wait is a
// wakeup every this often plus a condition variable for shutdown. It costs
// nothing while no job runs.
const RUN_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Success { duration: Duration },
    Failed { code: Option<i32>, duration: Duration },
    TimedOut { duration: Duration },
    Interrupted,
    SpawnError(String),
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub outcome: Outcome,
    pub log: PathBuf,
}

pub struct Runner {
    dir: PathBuf,
    stop: Arc<Stop>,
}

impl Runner {
    pub fn new(state_dir: &Path, stop: Arc<Stop>) -> std::io::Result<Runner> {
        let dir = state_dir.join("running");
        fs::create_dir_all(&dir)?;
        Ok(Runner { dir, stop })
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.json", id))
    }

    // Anything left in running/ belongs to a process that is no longer us.
    // Kill those groups so two copies of the same deploy never overlap.
    pub fn reap_stale(&self) {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(_) => continue,
            };
            match json::parse(&text) {
                Ok(record) => {
                    let pgid = record.get("pgid").and_then(|p| p.as_u64()).map(|p| p as i32);
                    let job = record.get("job").and_then(|j| j.as_str()).unwrap_or("?");
                    if let Some(pgid) = pgid {
                        if group_alive(pgid) {
                            eprintln!("hooksd: {}: reaping leftover process group {}", job, pgid);
                            terminate_group(pgid);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("hooksd: {}: ignoring malformed run record: {}", path.display(), e);
                }
            }
            let _ = fs::remove_file(&path);
        }
    }

    pub fn run(&self, job: &Job, sha: &str, log_dir: &Path) -> std::io::Result<RunReport> {
        // Output lives in <log_dir>/<job>/<date>/<time>-<sha>.log so retention is a
        // directory delete and a human can see which day a run belongs to.
        let rotation = crate::rotation::Rotation::new(log_dir);
        let log = rotation.run_log_path(&job.id, now(), sha)?;
        let stamp = format!("{}-{}", now(), short(sha));
        let script = self.dir.join(format!("{}-{}.sh", job.id, stamp));

        // set -e is what makes "the first non-zero exit stops the rest" true.
        // Without it the trailing "exit 0" wins, a failed deploy is reported as
        // success, and the commit is recorded as done. That is the one outcome
        // the whole design exists to prevent.
        let mut body = String::from("#!/bin/sh\nset -e\n");
        for command in &job.commands {
            body.push_str(command);
            body.push('\n');
        }
        body.push_str("exit 0\n");
        fs::write(&script, &body)?;

        let started = Instant::now();
        let mut child = {
            let log_file = fs::File::create(&log)?;
            let err_file = log_file.try_clone()?;
            let mut command = Command::new("/bin/sh");
            command
                .arg(&script)
                .current_dir(&job.dir)
                // Own group: pgid equals the child's pid, and a signal to the
                // group reaches everything the script starts.
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log_file))
                .stderr(Stdio::from(err_file));
            match command.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let _ = fs::remove_file(&script);
                    return Ok(RunReport {
                        outcome: Outcome::SpawnError(format!("cannot start /bin/sh: {}", e)),
                        log,
                    });
                }
            }
        };
        let pgid = child.id() as i32;

        write_atomic(
            &self.record_path(&job.id),
            format!(
                "{{\"job\":\"{}\",\"sha\":\"{}\",\"pgid\":{},\"started\":{}}}\n",
                escape(&job.id),
                escape(sha),
                pgid,
                now()
            )
            .as_bytes(),
        )?;

        let deadline = started + job.timeout;
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // The script can exit while its background children keep
                    // running. Take the group down so nothing is left behind.
                    terminate_group(pgid);
                    break match status.code() {
                        Some(0) => Outcome::Success { duration: started.elapsed() },
                        code => Outcome::Failed { code, duration: started.elapsed() },
                    };
                }
                Ok(None) => {
                    if self.stop.stopped() {
                        terminate_group(pgid);
                        let _ = child.wait();
                        break Outcome::Interrupted;
                    }
                    if Instant::now() >= deadline {
                        terminate_group(pgid);
                        let _ = child.wait();
                        break Outcome::TimedOut { duration: started.elapsed() };
                    }
                    // Sleep until the next look, but let a shutdown cut the sleep
                    // short: a stop must not wait out the remaining interval.
                    let seen = self.stop.epoch();
                    let wake_at = (Instant::now() + RUN_POLL).min(deadline);
                    self.stop.wait_change(seen, wake_at);
                }
                Err(e) => break Outcome::SpawnError(format!("cannot wait for the child: {}", e)),
            }
        };

        let _ = fs::remove_file(self.record_path(&job.id));
        let _ = fs::remove_file(&script);
        append_footer(&log, &outcome);
        Ok(RunReport { outcome, log })
    }
}

fn append_footer(log: &Path, outcome: &Outcome) {
    let line = match outcome {
        Outcome::Success { duration } => format!("--- hooksd: exit=0 in {:?}\n", duration),
        Outcome::Failed { code, duration } => {
            format!("--- hooksd: exit={:?} in {:?}\n", code, duration)
        }
        Outcome::TimedOut { duration } => format!("--- hooksd: timed out after {:?}\n", duration),
        Outcome::Interrupted => "--- hooksd: interrupted by shutdown\n".to_string(),
        Outcome::SpawnError(message) => format!("--- hooksd: {} \n", message),
    };
    if let Ok(mut file) = fs::OpenOptions::new().append(true).open(log) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn short(sha: &str) -> &str {
    if sha.len() >= 8 {
        &sha[..8]
    } else {
        sha
    }
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    crate::value::write_json(&Value::Str(text.to_string()), &mut out);
    out.trim_matches('"').to_string()
}

// SIGTERM the group, wait briefly, then SIGKILL whatever is left.
pub fn terminate_group(pgid: i32) {
    if pgid <= 0 {
        return;
    }
    send(pgid, SIGTERM);
    let deadline = Instant::now() + KILL_GRACE;
    while Instant::now() < deadline {
        if !group_alive(pgid) {
            return;
        }
        thread::sleep(POLL);
    }
    send(pgid, SIGKILL);
}

fn group_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    let entries = match fs::read_dir("/proc") {
        Ok(entries) => entries,
        // Without /proc, fall back to asking the kernel whether the group exists.
        Err(_) => return send_checked(pgid, 0),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        // /proc/<pid>/stat is "pid (comm) state ppid pgrp ...". comm can contain
        // spaces and parentheses, so split after the last ')'.
        let stat = match fs::read_to_string(format!("/proc/{}/stat", pid)) {
            Ok(stat) => stat,
            Err(_) => continue,
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        let _ppid = fields.next();
        let pgrp = fields.next().and_then(|p| p.parse::<i32>().ok());
        if pgrp != Some(pgid) {
            continue;
        }
        // A zombie has already exited; it only waits to be reaped, so it cannot
        // be killed and must not extend a shutdown.
        let state = stat[close + 1..].split_whitespace().next().unwrap_or("");
        if state == "Z" {
            continue;
        }
        return true;
    }
    false
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

fn send(pgid: i32, signal: i32) {
    let _ = send_checked(pgid, signal);
}

fn send_checked(pgid: i32, signal: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // A negative pid means "the whole process group".
    unsafe { kill(-pgid, signal) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Mode, Sync};
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        crate::testutil::scratch(&format!("exec-{}", name))
    }

    fn job(name: &str, dir: &Path, commands: &[&str], timeout: u64) -> Job {
        Job {
            id: name.to_string(),
            url: "local".to_string(),
            branch: "main".to_string(),
            dir: dir.to_path_buf(),
            sync: Sync::Run,
            mode: Mode::Poll,
            commands: commands.iter().map(|c| c.to_string()).collect(),
            poll: Duration::from_secs(5),
            timeout: Duration::from_secs(timeout),
            retry: Duration::from_secs(1),
            max_attempts: 3,
            keep_run_logs: None,
            keep_event_logs: None,
        }
    }

    fn runner(dir: &Path) -> Runner {
        Runner::new(dir, Stop::new()).expect("runner")
    }

    #[test]
    fn captures_output_and_reports_success() {
        let base = temp_dir("success");
        let job = job("ok", &base, &["echo one", "echo two"], 30);
        let r = runner(&base);
        let report = r.run(&job, &"a".repeat(40), &base.join("logs")).expect("run");
        assert!(matches!(report.outcome, Outcome::Success { .. }), "{:?}", report.outcome);
        let text = fs::read_to_string(&report.log).expect("log");
        assert!(text.contains("one"), "{}", text);
        assert!(text.contains("two"), "{}", text);
        assert!(text.contains("exit=0"), "{}", text);
    }

    #[test]
    fn runs_in_the_configured_directory() {
        let base = temp_dir("cwd");
        let work = base.join("work");
        fs::create_dir_all(&work).expect("work");
        let job = job("cwd", &work, &["pwd"], 30);
        let r = runner(&base);
        let report = r.run(&job, &"b".repeat(40), &base.join("logs")).expect("run");
        let text = fs::read_to_string(&report.log).expect("log");
        let expected = fs::canonicalize(&work).expect("canonical");
        assert!(text.contains(expected.to_str().expect("utf8")), "{}", text);
    }

    #[test]
    fn stops_at_the_first_failure() {
        let base = temp_dir("stops");
        // A nested shell, because a bare "exit 7" would end the script itself
        // and would pass even with set -e removed. This one returns to the
        // script, so only set -e can stop the commands after it.
        let job = job("stops", &base, &["echo before", "sh -c 'exit 7'", "echo after"], 30);
        let r = runner(&base);
        let report = r.run(&job, &"c".repeat(40), &base.join("logs")).expect("run");
        assert!(
            matches!(report.outcome, Outcome::Failed { code: Some(7), .. }),
            "{:?}",
            report.outcome
        );
        let text = fs::read_to_string(&report.log).expect("log");
        assert!(text.contains("before"));
        assert!(!text.contains("after"), "should not reach later commands: {}", text);
    }

    // Each test uses its own marker duration so parallel tests never see each
    // other's processes in the ps check.
    #[test]
    fn a_timeout_kills_the_whole_group() {
        let base = temp_dir("timeout");
        let job = job("slow", &base, &["sleep 917 &", "sleep 917"], 1);
        let r = runner(&base);
        let started = Instant::now();
        let report = r.run(&job, &"d".repeat(40), &base.join("logs")).expect("run");
        assert!(matches!(report.outcome, Outcome::TimedOut { .. }), "{:?}", report.outcome);
        assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
        assert_no_leftovers("sleep 917");
        let text = fs::read_to_string(&report.log).expect("log");
        assert!(text.contains("timed out"), "{}", text);
    }

    #[test]
    fn background_children_do_not_outlive_a_successful_run() {
        let base = temp_dir("straggler");
        let job = job("straggler", &base, &["sleep 918 &", "echo done"], 30);
        let r = runner(&base);
        let report = r.run(&job, &"e".repeat(40), &base.join("logs")).expect("run");
        assert!(matches!(report.outcome, Outcome::Success { .. }), "{:?}", report.outcome);
        assert_no_leftovers("sleep 918");
    }

    #[test]
    fn leaves_no_record_or_script_behind() {
        let base = temp_dir("cleanup");
        let job = job("clean", &base, &["true"], 30);
        let r = runner(&base);
        r.run(&job, &"f".repeat(40), &base.join("logs")).expect("run");
        assert!(!r.record_path("clean").exists());
        let scripts: Vec<_> = fs::read_dir(base.join("running"))
            .expect("read")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".sh"))
            .collect();
        assert!(scripts.is_empty(), "scripts left: {:?}", scripts);
    }

    #[test]
    fn reaps_a_group_from_a_previous_life() {
        let base = temp_dir("reap");
        let r = runner(&base);
        // Start a group that looks like a run this process did not start.
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 60")
            .process_group(0)
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn");
        let pgid = child.id() as i32;
        write_atomic(
            &r.record_path("ghost"),
            format!("{{\"job\":\"ghost\",\"sha\":\"x\",\"pgid\":{},\"started\":0}}\n", pgid)
                .as_bytes(),
        )
        .expect("record");
        r.reap_stale();
        let _ = child.wait();
        assert!(!r.record_path("ghost").exists(), "record should be removed");
        assert!(!group_alive(pgid), "group should be dead");
    }

    #[test]
    fn interruption_stops_the_run() {
        let base = temp_dir("interrupt");
        let stop = Stop::new();
        let runner = Runner::new(&base, stop.clone()).expect("runner");
        let job = job("long", &base, &["sleep 919"], 120);
        let logs = base.join("logs");
        let handle = thread::spawn(move || runner.run(&job, &"0".repeat(40), &logs));
        thread::sleep(Duration::from_millis(300));
        let stopped_at = Instant::now();
        stop.stop();
        let report = handle.join().expect("join").expect("run");
        assert_eq!(report.outcome, Outcome::Interrupted);
        // The wait between looks must be cut short by the stop, not run out.
        assert!(
            stopped_at.elapsed() < Duration::from_secs(1),
            "an interrupted run must stop at once, took {:?}",
            stopped_at.elapsed()
        );
        assert_no_leftovers("sleep 919");
    }

    #[test]
    fn a_reaped_group_counts_as_dead_even_if_a_zombie_lingers() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .process_group(0)
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn");
        let pgid = child.id() as i32;
        // Do not wait yet: the exited child stays a zombie in this group.
        let started = Instant::now();
        terminate_group(pgid);
        assert!(
            started.elapsed() < KILL_GRACE,
            "a zombie must not hold up termination, took {:?}",
            started.elapsed()
        );
        let _ = child.wait();
    }

    fn assert_no_leftovers(pattern: &str) {
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("ps -eo args | grep -F '{}' | grep -v grep || true", pattern))
            .output()
            .expect("ps");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.trim().is_empty(), "leftover processes: {}", text);
    }
}
