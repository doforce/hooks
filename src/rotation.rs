// Where run output goes and how long it stays.
//
// Layout, all under log_dir:
//
//   <job>/<date>/<time>-<sha>.log     one file per run
//   events/<date>.jsonl               the event stream
//
// Date directories make retention a directory delete instead of a scan over
// thousands of files, and they are obvious to a human reading the tree.

use crate::events::{day_stamp, EventLog};
use std::fs;
use std::path::{Path, PathBuf};

// Formats a unix second as HHMMSS in UTC, matching the date directories.
pub fn clock_stamp(unix_seconds: u64) -> String {
    let secs = unix_seconds % 86_400;
    format!("{:02}{:02}{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

pub struct Rotation {
    log_dir: PathBuf,
}

impl Rotation {
    pub fn new(log_dir: &Path) -> Rotation {
        Rotation { log_dir: log_dir.to_path_buf() }
    }

    pub fn job_dir(&self, job_id: &str) -> PathBuf {
        self.log_dir.join(job_id)
    }

    // Created on demand; the caller writes the file into it.
    pub fn run_dir(&self, job_id: &str, now_unix: u64) -> std::io::Result<PathBuf> {
        let dir = self.job_dir(job_id).join(day_stamp(now_unix));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn run_log_path(&self, job_id: &str, now_unix: u64, sha: &str) -> std::io::Result<PathBuf> {
        let dir = self.run_dir(job_id, now_unix)?;
        let short = if sha.len() >= 8 { &sha[..8] } else { sha };
        Ok(dir.join(format!("{}-{}.log", clock_stamp(now_unix), short)))
    }

    // Deletes run-log day directories older than keep_days for one job, and the
    // job directory itself once it holds nothing. Returns directories removed.
    pub fn prune_runs(&self, job_id: &str, keep_days: u32, now_unix: u64) -> std::io::Result<usize> {
        if keep_days == 0 {
            return Ok(0);
        }
        // Keeping N days means today plus the N-1 days before it survive.
        let cutoff = day_stamp(now_unix.saturating_sub((keep_days as u64 - 1) * 86_400));
        let job_dir = self.job_dir(job_id);
        let entries = match fs::read_dir(&job_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // Only date-shaped directory names are ours to delete.
            if !is_day_stamp(name) {
                continue;
            }
            if name < cutoff.as_str() {
                match fs::remove_dir_all(&path) {
                    Ok(()) => removed += 1,
                    Err(e) => eprintln!("hooksd: cannot remove {}: {}", path.display(), e),
                }
            }
        }
        // Remove the job directory if every day is gone and nothing else lives there.
        if let Ok(mut entries) = fs::read_dir(&job_dir) {
            if entries.next().is_none() {
                let _ = fs::remove_dir(&job_dir);
            }
        }
        Ok(removed)
    }

    // Prunes runs for every job and the event file, then reports what it did.
    // jobs carries each job's run-log retention and its own event retention, or
    // None when it wants the shared event retention.
    pub fn prune_all(
        &self,
        jobs: &[JobRetention],
        event_log: &EventLog,
        keep_event_days: u32,
        now_unix: u64,
    ) -> Summary {
        let mut summary = Summary::default();
        for job in jobs {
            match self.prune_runs(&job.id, job.keep_run_days, now_unix) {
                Ok(n) => summary.run_days_removed += n,
                Err(e) => eprintln!("hooksd: {}: cannot prune run logs: {}", job.id, e),
            }
        }
        // A job with a shorter event retention gets its own lines dropped first.
        // The shared file is only deleted in full once every job's copy is gone.
        let mut per_job_dropped = 0;
        for job in jobs {
            if let Some(keep) = job.keep_event_days {
                if keep < keep_event_days {
                    match event_log.prune_job(&job.id, keep, now_unix) {
                        Ok(n) => per_job_dropped += n,
                        Err(e) => eprintln!("hooksd: {}: cannot prune its events: {}", job.id, e),
                    }
                }
            }
        }
        summary.event_files_partially_pruned = per_job_dropped;
        // The open handle must go before the file can be deleted on all systems.
        event_log.close();
        match event_log.prune(keep_event_days, now_unix) {
            Ok(n) => summary.event_files_removed += n,
            Err(e) => eprintln!("hooksd: cannot prune event logs: {}", e),
        }
        summary
    }
}

// What a job wants kept: run logs by days, events by days or the shared default.
#[derive(Debug, Clone)]
pub struct JobRetention {
    pub id: String,
    pub keep_run_days: u32,
    pub keep_event_days: Option<u32>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub run_days_removed: usize,
    pub event_files_partially_pruned: usize,
    pub event_files_removed: usize,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.run_days_removed == 0
            && self.event_files_partially_pruned == 0
            && self.event_files_removed == 0
    }
}

fn is_day_stamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(|b| b.is_ascii_digit())
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[8..].iter().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        crate::testutil::scratch(&format!("rot-{}", name))
    }

    const BASE: u64 = 1_700_000_000; // 2023-11-14T22:13:20Z
    const DAY: u64 = 86_400;

    #[test]
    fn formats_a_clock_stamp() {
        assert_eq!(clock_stamp(0), "000000");
        assert_eq!(clock_stamp(3_600), "010000");
        assert_eq!(clock_stamp(3_661), "010101");
        assert_eq!(clock_stamp(BASE), "221320");
        assert_eq!(clock_stamp(86_399), "235959");
    }

    #[test]
    fn run_logs_land_in_a_job_and_date_directory() {
        let dir = temp_dir("layout");
        let rot = Rotation::new(&dir);
        let path = rot.run_log_path("site", BASE, &"a".repeat(40)).expect("path");
        let parent = path.parent().expect("parent");
        assert!(parent.is_dir(), "the date directory should be created");
        assert!(!path.exists(), "the log file itself is created by the run");
        assert_eq!(
            path,
            dir.join("site").join("2023-11-14").join("221320-aaaaaaaa.log")
        );
    }

    #[test]
    fn two_runs_at_the_same_time_share_a_log_name() {
        // Same second, same commit: the name collides, and later runs append.
        // A different commit always gets its own file.
        let dir = temp_dir("collide");
        let rot = Rotation::new(&dir);
        let a = rot.run_log_path("j", BASE, &"a".repeat(40)).expect("a");
        let b = rot.run_log_path("j", BASE, &"b".repeat(40)).expect("b");
        assert_ne!(a, b);
    }

    #[test]
    fn pruning_removes_old_day_directories() {
        let dir = temp_dir("prune");
        let rot = Rotation::new(&dir);
        for offset in 0..5u64 {
            let when = BASE - offset * DAY;
            let path = rot.run_log_path("site", when, &"c".repeat(40)).expect("path");
            std::fs::write(&path, "output\n").expect("write");
        }
        let removed = rot.prune_runs("site", 2, BASE).expect("prune");
        assert_eq!(removed, 3, "five days, two kept");

        let days: Vec<String> = std::fs::read_dir(dir.join("site"))
            .expect("read")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(days.len(), 2);
        assert!(days.contains(&day_stamp(BASE)));
        assert!(days.contains(&day_stamp(BASE - DAY)));
    }

    #[test]
    fn pruning_ignores_directories_that_are_not_dates() {
        let dir = temp_dir("foreign");
        let rot = Rotation::new(&dir);
        std::fs::create_dir_all(dir.join("site").join("keep-me")).expect("mkdir");
        std::fs::write(dir.join("site").join("keep-me").join("x.log"), "x").expect("write");
        rot.prune_runs("site", 1, BASE).expect("prune");
        assert!(dir.join("site").join("keep-me").exists());
    }

    #[test]
    fn the_job_directory_disappears_when_it_empties() {
        let dir = temp_dir("cleanup");
        let rot = Rotation::new(&dir);
        let path = rot.run_log_path("old", BASE - 30 * DAY, &"d".repeat(40)).expect("path");
        std::fs::write(&path, "x").expect("write");
        rot.prune_runs("old", 1, BASE).expect("prune");
        assert!(!dir.join("old").exists(), "empty job directory should go");
    }

    #[test]
    fn keeping_zero_days_disables_run_pruning() {
        let dir = temp_dir("zero");
        let rot = Rotation::new(&dir);
        let path = rot.run_log_path("site", BASE - 30 * DAY, &"e".repeat(40)).expect("path");
        std::fs::write(&path, "x").expect("write");
        assert_eq!(rot.prune_runs("site", 0, BASE).expect("prune"), 0);
        assert!(path.exists());
    }

    #[test]
    fn prune_all_covers_runs_and_events() {
        let dir = temp_dir("all");
        let rot = Rotation::new(&dir);
        let events = EventLog::new(&dir.join("events"));
        events.ensure().expect("ensure");
        for offset in 0..4u64 {
            let when = BASE - offset * DAY;
            let path = rot.run_log_path("a", when, &"f".repeat(40)).expect("path");
            std::fs::write(&path, "x").expect("write");
            std::fs::write(
                events.path_for(when),
                "{\"event\":\"x\"}\n",
            )
            .expect("write");
        }
        let summary = rot.prune_all(
            &[JobRetention { id: "a".into(), keep_run_days: 2, keep_event_days: None }],
            &events,
            2,
            BASE,
        );
        assert_eq!(summary.run_days_removed, 2);
        assert_eq!(summary.event_files_removed, 2);
        assert!(!summary.is_empty());

        let left = std::fs::read_dir(dir.join("a"))
            .expect("read")
            .flatten()
            .count();
        assert_eq!(left, 2);
    }

    #[test]
    fn a_missing_job_directory_is_not_an_error() {
        let dir = temp_dir("missing");
        let rot = Rotation::new(&dir);
        assert_eq!(rot.prune_runs("nobody", 7, BASE).expect("prune"), 0);
    }

    #[test]
    fn day_stamp_shape_detection() {
        assert!(is_day_stamp("2023-11-14"));
        assert!(!is_day_stamp("2023-11"));
        assert!(!is_day_stamp("20231114xx"));
        assert!(!is_day_stamp("site"));
    }
}
